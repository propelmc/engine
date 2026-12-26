//! The 2 MiB hugepage pool (spec §3.3): its page size, the arithmetic every grow and release
//! uses, and the sysfs knobs behind it.
//!
//! Propel grows the pool for a hot file and records how many pages it added (`grown`), so a
//! release hands back only what Propel grew and nothing uses, never an administrator's
//! boot-time reservation. Callers serialize grow/create/release through one host-wide lock (the
//! hot tier's), so two builds never both see the same free pages.

use crate::{PropelError, Result};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How a process treats the host's pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// `propel-engine serve --hugepages static`: the pool is the host's boot-time reservation; Propel
    /// never writes `nr_hugepages` and admits against what is free.
    pub fixed: bool,
    /// Requests that the pool can't grow for take small pages instead
    /// ([`BackingDecision::fallback`](crate::backing::BackingDecision::fallback)).
    pub does_without: bool,
}

impl Policy {
    /// Of a daemon that decided on `backing`.
    pub fn of(fixed: bool, backing: &crate::backing::BackingDecision) -> Policy {
        Policy {
            fixed,
            does_without: backing.fallback.is_some(),
        }
    }

    /// How often to defragment at most.
    fn defragment_every(self) -> Duration {
        match self.does_without {
            true => DEFRAGMENT_SELDOM,
            false => DEFRAGMENT_EVERY,
        }
    }
}

static POLICY: Mutex<Policy> = Mutex::new(Policy {
    fixed: false,
    does_without: false,
});

/// Sets this process's (the daemon, once at startup).
pub fn set_policy(p: Policy) {
    *POLICY.lock().unwrap_or_else(PoisonError::into_inner) = p;
}

/// One hugetlb page.
pub const PAGE_BYTES: u64 = crate::backing::HUGEPAGE_MIB << 20;

/// Pages a file of `bytes` takes on hugetlbfs.
pub fn pages_for_bytes(bytes: u64) -> u64 {
    bytes.div_ceil(PAGE_BYTES)
}

/// Pages the regular files directly in `dir` take on hugetlbfs: what Propel's hot snapshots hold
/// in its mount (each file's pages are allocated or reserved). 0 when `dir` can't be read.
pub fn files_pages(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(std::fs::Metadata::is_file)
                .map(|m| pages_for_bytes(m.len()))
                .sum()
        })
        .unwrap_or(0)
}

/// Pages a new mapping can take: `free_hugepages` still counts the pages reserved by mappings
/// that haven't faulted them yet (every unwritten page of a hot file), so those are taken.
pub fn usable(free: u64, resv: u64) -> u64 {
    free.saturating_sub(resv)
}

/// The `nr_hugepages` to write so `need` pages are usable with `slack` to spare: `None` when
/// `need` already is.
pub fn grow_target(total: u64, usable: u64, need: u64, slack: u64) -> Option<u64> {
    (usable < need).then(|| total - usable.min(total) + need + slack)
}

/// What the pool's arithmetic reads and writes: the host's sysfs knobs and Propel's record of
/// what it grew ([`Pool`]), or a simulated host (`crate::hostmodel`). Every caller serializes
/// through the hot-tier lock.
pub trait PoolSys {
    /// `nr_hugepages`, surplus pages included.
    fn total(&self) -> Result<u64>;
    /// The pages in the pool to stay, i.e. what a write of `nr_hugepages` sets ([`persistent`]).
    fn persistent(&self) -> Result<u64>;
    /// Pages a new mapping can take ([`usable`]).
    fn usable(&self) -> Result<u64>;
    /// Writes `nr_hugepages`. A grow takes surplus pages back first and may be granted short; a
    /// shrink always leaves `n`, the pages in use beyond it as surplus.
    fn set_total(&self, n: u64) -> Result<()>;
    /// Pages Propel added and hasn't handed back.
    fn grown(&self) -> u64;
    fn set_grown(&self, n: u64) -> Result<()>;
    /// The static policy: never grown or shrunk.
    fn fixed(&self) -> bool;
    /// `MemAvailable` in bytes, when known: growing the pool takes its pages out of it, so a
    /// grow must leave what 4 KiB guests were promised ([`grow_leaves_ram`]). `None` skips that
    /// check (a sysfs stand-in in tests).
    fn mem_available(&self) -> Option<u64>;
    /// Asks the kernel to make 2 MiB blocks out of memory too fragmented to give them, as `how`
    /// says ([`defragment`]), each way at most once per [`DEFRAGMENT_EVERY`] (compacting again at
    /// once after a grow it helped, [`PoolSys::compacting_helps`]). Whether it did
    /// anything (else growing again is pointless).
    fn defragment(&self, how: Defragment) -> bool;
    /// Compacts once more for the same grow, after a [`PoolSys::defragment`] that gained pages.
    /// Whether the kernel took it.
    fn compact_again(&self) -> bool;
    /// A short grow got its pages after all: the next short one may compact at once, rather than
    /// drop the caches or be refused within [`DEFRAGMENT_EVERY`].
    fn compacting_helps(&self);
    /// How a grow ended: `Some` of the pages that were needed, when they couldn't be made though the
    /// memory is there ([`in_pieces`]), `None` when they are there.
    fn ended(&self, short_of: Option<u64>) {
        let _ = short_of;
    }
}

/// Where the kernel takes requests about its memory.
pub const PROC_VM: &str = "/proc/sys/vm";

/// How the kernel is asked for contiguous 2 MiB blocks, the gentlest first ([`Defragment::ALL`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Defragment {
    /// Move pages together. Nothing is lost.
    Compact,
    /// Drop the clean page cache first, the whole host's: every other program reads its files
    /// from disk again. Only for a request that would be refused without it.
    DropCaches,
}

impl Defragment {
    /// Every way, in the order a short grow tries them.
    pub const ALL: [Defragment; 2] = [Defragment::Compact, Defragment::DropCaches];
}

/// Defragments memory as `how` says, so a short grow can find contiguous 2 MiB blocks it
/// couldn't before. `vm` is [`PROC_VM`]; whether the kernel took a request.
pub fn defragment(vm: &Path, how: Defragment) -> bool {
    let dropped = how == Defragment::DropCaches && std::fs::write(vm.join("drop_caches"), "3").is_ok();
    let compacted = std::fs::write(vm.join("compact_memory"), "1").is_ok();
    dropped || compacted
}

/// How often an admission may [`defragment`] in one way: it works on the whole host's memory under
/// the hot-tier lock, and a request retried as idle hot tiers are evicted, or while it waits for
/// room, would ask again each time with little to gain.
pub const DEFRAGMENT_EVERY: Duration = Duration::from_secs(30);

/// The same where a request that isn't granted them does without ([`Policy::does_without`]). Each start would
/// have all of the host's memory moved about, and its caches dropped, for pages that weren't to be had
/// a moment ago. Pages that are there meanwhile are granted without it.
pub const DEFRAGMENT_SELDOM: Duration = Duration::from_secs(300);

/// The pages that the last grow was short of ([`PoolSys::ended`]).
static SHORT_OF: Mutex<Option<u64>> = Mutex::new(None);

/// Whether the host's pool still can't grow as far as it was last asked to: that failed, and the host has
/// no more free pieces of 2 MiB now. Of what the pool has the pages for it says nothing: a smaller request may get
/// them all the while.
pub fn cannot_grow(pool: &Pool) -> bool {
    let need = *SHORT_OF.lock().unwrap_or_else(PoisonError::into_inner);
    need.is_some_and(|need| short_still(need, pool.usable().unwrap_or(0), free_pieces()))
}

/// Whether `need` pages are more than the pool has to give (`usable`) and the host could add at once
/// (`pieces`; `None`: the kernel doesn't say).
fn short_still(need: u64, usable: u64, pieces: Option<u64>) -> bool {
    pieces.is_none_or(|p| usable + p < need)
}

fn free_pieces() -> Option<u64> {
    #[cfg(target_os = "linux")]
    return crate::thp::free_blocks();
    #[cfg(not(target_os = "linux"))]
    None
}

/// How long a short grow goes on compacting while each try still gains pages. On a host whose
/// memory other programs churn, one pass rarely frees enough blocks, though there are gigabytes
/// to make them of: 25 passes once brought 350 of 832 pages to all of them in 1.6 s.
pub const DEFRAGMENT_FOR: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });

/// When an admission last compacted memory, unless its grow then succeeded
/// ([`PoolSys::compacting_helps`]).
static COMPACTED: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether `every` has passed since `last`, which is set to `now` if so.
fn defragment_due(last: &Mutex<Option<Instant>>, now: Instant, every: Duration) -> bool {
    let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
    let due = last.is_none_or(|t| now.duration_since(t) >= every);
    if due {
        *last = Some(now);
    }
    due
}

/// Whether growing the pool by `grow` pages leaves `MemAvailable` (`avail`) covering what live
/// 4 KiB guests (and sandboxes) were promised and haven't consumed (`ram_promised`), plus the
/// headroom: hugepages are taken out of free memory, so an unchecked grow could push the kernel
/// into OOM-killing a live guest that was admitted against that RAM.
pub fn grow_leaves_ram(avail: u64, grow: u64, ram_promised: u64) -> bool {
    avail >= ram_floor(ram_promised) && grow <= growable(avail, ram_promised)
}

/// The most pages the pool can grow by under [`grow_leaves_ram`].
fn growable(avail: u64, ram_promised: u64) -> u64 {
    avail.saturating_sub(ram_floor(ram_promised)) / PAGE_BYTES
}

fn ram_floor(ram_promised: u64) -> u64 {
    ram_promised.saturating_add(crate::instance::RAM_HEADROOM_MIB << 20)
}

fn read_knob(sysfs: &Path, name: &str) -> Result<u64> {
    let p = sysfs.join(name);
    std::fs::read_to_string(&p)
        .map_err(|e| PropelError::io("read", &p, e))?
        .trim()
        .parse()
        .map_err(|e| PropelError::Internal(format!("{}: {e}", p.display())))
}

/// The pages in the pool to stay: `nr_hugepages` without the surplus ones, which were in use as
/// the pool shrank below them. Those are handed back already: the kernel frees each with its
/// last user, unless a grow takes it back first. One freed between the two reads would count
/// twice, so they are read again until none was.
pub fn persistent(sysfs: &Path) -> Result<u64> {
    let surplus = || read_knob(sysfs, "surplus_hugepages");
    let mut before = surplus()?;
    loop {
        let total = read_knob(sysfs, "nr_hugepages")?;
        let after = surplus()?;
        if after == before {
            return Ok(total.saturating_sub(after));
        }
        before = after;
    }
}

/// Grows `sys`'s pool until `need()` pages are usable (plus `slack`), reading the grant back. A
/// short one (the RAM is there, but fragmented) is asked for again after each way to
/// [`PoolSys::defragment`], the gentlest first, and again while that gains pages (at most
/// [`DEFRAGMENT_FOR`]); still short, it is `capacity_exhausted` with the pool restored, never a
/// partial grant. A grow that would leave less RAM than `ram_promised()`
/// (4 KiB guests' unconsumed promises, and whatever the caller is about to take besides) plus the
/// headroom is refused (first, and again before each further try) — without the slack, then at all.
/// That refusal counts as available what the pool could have grown to as well: the rest is what
/// freeing RAM has to bring ([`crate::snapshots::eviction_could_help`]).
///
/// `need` is evaluated before each read of the free count, because it includes what running
/// VMs may still fault in, and they keep faulting: a page one of them takes leaves the free
/// count and its outstanding promise together, so a need computed *before* the read is never
/// short — while one computed before the grow and checked after it would be (a VM faulting in
/// the meantime looks like a short grant).
///
/// The record of grown pages is raised *before* `nr_hugepages` is (and trimmed to the grant
/// after): a SIGKILL between the two never leaves pages Propel grew unrecorded.
///
/// Under the static policy ([`PoolSys::fixed`]) it never grows: `need()` must fit what is usable.
pub fn ensure_usable(
    sys: &dyn PoolSys,
    need: &dyn Fn() -> u64,
    ram_promised: &dyn Fn() -> u64,
    slack: u64,
) -> Result<()> {
    let want = need();
    let (total, free) = (sys.total()?, sys.usable()?);
    if sys.fixed() {
        return if free >= want {
            Ok(())
        } else {
            Err(PropelError::CapacityExhausted {
                unit: "pages".into(),
                resource: format!(
                    "{MEMORY} (the static pool of {total} 2 MiB pages is short; reserve more with hugepages= at boot)"
                ),
                need: want,
                available: free,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            })
        };
    }
    let Some(mut target) = grow_target(total, free, want, slack) else {
        return Ok(());
    };
    if let Some(avail) = sys.mem_available() {
        let promised = ram_promised();
        if !grow_leaves_ram(avail, target - total, promised) {
            // Without the slack, then not at all.
            target = grow_target(total, free, want, 0).unwrap_or(total);
            if !grow_leaves_ram(avail, target - total, promised) {
                return Err(short_of_ram(want, free, avail, promised));
            }
        }
    }
    // A grow takes surplus pages back first, so they count as grown again.
    let base = sys.persistent()?;
    let grown = recorded(sys, base);
    let mut wanted = grown + target.saturating_sub(base);
    sys.set_grown(wanted)?;
    if let Err(e) = sys.set_total(target) {
        let _ = sys.set_grown(grown);
        return Err(e);
    }
    // `need` before the free count, as above.
    let grant = || -> Result<(u64, u64, u64)> { Ok((sys.persistent()?, need(), sys.usable()?)) };
    let mut got = grant()?;
    let mut until = None;
    let mut no_ram = None;
    'ways: for how in Defragment::ALL {
        if got.2 >= got.1 {
            break;
        }
        let until = *until.get_or_insert_with(|| Instant::now() + DEFRAGMENT_FOR);
        let mut again = false;
        loop {
            // Other programs may have taken what was free when this grow began: then without the
            // slack, then no further.
            if let Some(avail) = sys.mem_available() {
                let promised = ram_promised();
                if !grow_leaves_ram(avail, target.saturating_sub(got.0), promised) {
                    let more = got.1 - got.2;
                    if !grow_leaves_ram(avail, more, promised) {
                        no_ram = Some(short_of_ram(got.1, got.2, avail, promised));
                        break 'ways;
                    }
                    target = got.0 + more;
                    wanted = grown + target.saturating_sub(base);
                }
            }
            // Recorded as granted meanwhile: defragmenting takes a while, and a SIGKILL then must
            // not leave pages on record that Propel never grew.
            let _ = sys.set_grown(grown + got.0.saturating_sub(base));
            let asked = if again {
                sys.compact_again()
            } else {
                sys.defragment(how)
            };
            if !(asked && sys.set_grown(wanted).is_ok() && sys.set_total(target).is_ok()) {
                break;
            }
            let had = got.0;
            got = grant()?;
            if got.2 >= got.1 || got.0 <= had || Instant::now() >= until {
                break;
            }
            again = true;
        }
    }
    let (granted, need, free_now) = got;
    if until.is_some() && free_now >= need {
        sys.compacting_helps();
    }
    if free_now < need {
        let _ = sys.set_total(base);
        let _ = sys.set_grown(grown);
        return Err(no_ram.unwrap_or_else(|| {
            sys.ended(Some(need));
            PropelError::CapacityExhausted {
                unit: "pages".into(),
                resource: format!("{MEMORY} ({IN_PIECES} {granted} of {target} 2 MiB pages)"),
                need,
                available: free_now,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            }
        }));
    }
    sys.ended(None);
    sys.set_grown(grown + granted.saturating_sub(base))
}

/// How the refusal of a grow begins whose memory is there, but in small pieces ([`in_pieces`]).
const IN_PIECES: &str = "the host could make only";

/// Whether `e` refuses a grow though the host has the memory: it is in pieces the kernel can't put together.
/// Why, in words (`the host could make only 449 of 1088 2 MiB pages`). `None` for any other refusal, a real
/// lack of memory first of all.
pub fn in_pieces(e: &PropelError) -> Option<String> {
    let PropelError::CapacityExhausted { resource, .. } = e else {
        return None;
    };
    // More may have been noted behind it ([`PropelError::noting`]).
    let why = &resource[resource.find(IN_PIECES)?..];
    Some(why.split([';', ')']).next().unwrap_or(why).to_owned())
}

/// What a refusal over 2 MiB pages is short of: a person's word for them, whose numbers are in MiB
/// ([`crate::error::shortfall`]).
pub const MEMORY: &str = "memory";

/// The refusal of a grow that `avail` bytes of RAM don't allow beside `promised`: `need` pages are
/// wanted and `free` are usable. What is available leaves out what RAM must keep.
fn short_of_ram(need: u64, free: u64, avail: u64, promised: u64) -> PropelError {
    PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: MEMORY.to_owned(),
        need,
        available: free + growable(avail, promised),
        retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
    }
}

/// Propel's record, cut to the `base` pages the pool has: a daemon killed as it grew the pool
/// left more on record than it got. Only what can't exist is cut. Beside an administrator's
/// pages, such a record still claims some of them.
fn recorded(sys: &dyn PoolSys, base: u64) -> u64 {
    sys.grown().min(base)
}

/// Whether `sys` has pages that Propel didn't grow, an administrator's: they stay in it, whoever had them last. Yes
/// too where that can't be read.
pub fn has_others(sys: &dyn PoolSys) -> bool {
    !sys.persistent().is_ok_and(|pages| pages <= sys.grown())
}

/// The pages Propel grew that nothing uses now, beyond `keep` usable ones: what [`release`] hands
/// back. None under the static policy.
pub fn spare(sys: &dyn PoolSys, keep: u64) -> u64 {
    if sys.grown() == 0 || sys.fixed() {
        return 0;
    }
    match (sys.persistent(), sys.usable()) {
        (Ok(base), Ok(free)) => recorded(sys, base).min(free.saturating_sub(keep)),
        _ => 0,
    }
}

/// Hands back every page Propel grew that nothing uses now (after a hot file is removed or an
/// instance is gone), keeping `keep` usable: what live instances were promised and haven't
/// consumed yet ([`crate::instance::outstanding`]). A page taken between the read of the free
/// count and the write stays until its user lets go, as surplus: handed back like the others,
/// or the record would keep a page the kernel frees by itself, and a later release take one of
/// the administrator's for it. Best effort; nothing under the static policy.
pub fn release(sys: &dyn PoolSys, keep: u64) {
    release_up_to(sys, keep, u64::MAX);
}

/// [`release`] of at most `most` pages.
pub fn release_up_to(sys: &dyn PoolSys, keep: u64, most: u64) {
    if sys.grown() == 0 || sys.fixed() {
        return;
    }
    if let Ok(base) = sys.persistent() {
        let grown = recorded(sys, base);
        let back = spare(sys, keep).min(most);
        let left = if back > 0 && sys.set_total(base - back).is_ok() {
            grown - back
        } else {
            grown
        };
        if left != sys.grown() {
            let _ = sys.set_grown(left);
        }
    }
}

/// The pool's sysfs directory and the file recording how many pages Propel grew it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    pub sysfs: PathBuf,
    pub grown_file: PathBuf,
    /// The static policy ([`Policy::fixed`]): never grown or shrunk.
    pub fixed: bool,
    /// Where `MemAvailable` is read (`/proc/meminfo`); `None`: unknown, never checked.
    pub meminfo: Option<PathBuf>,
    /// Where the kernel is asked to defragment ([`PROC_VM`]); `None`: never.
    pub vm: Option<PathBuf>,
    /// How often, at most: [`DEFRAGMENT_EVERY`] or [`DEFRAGMENT_SELDOM`].
    pub defragment_every: Duration,
}

impl Pool {
    /// The host's 2 MiB pool, with Propel's record under `run_dir`, treated as [`set_policy`] says.
    pub fn host(run_dir: &Path) -> Pool {
        Pool::treated(run_dir, *POLICY.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn treated(run_dir: &Path, how: Policy) -> Pool {
        Pool {
            sysfs: PathBuf::from(crate::probe::HUGEPAGES_2M_SYSFS),
            grown_file: run_dir.join("hugepages.grown"),
            fixed: how.fixed,
            meminfo: Some(PathBuf::from("/proc/meminfo")),
            vm: Some(PathBuf::from(PROC_VM)),
            defragment_every: how.defragment_every(),
        }
    }

    pub fn total(&self) -> Result<u64> {
        read_knob(&self.sysfs, "nr_hugepages")
    }

    /// [`persistent`] of the host's pool.
    pub fn persistent(&self) -> Result<u64> {
        persistent(&self.sysfs)
    }

    pub fn usable(&self) -> Result<u64> {
        Ok(usable(
            read_knob(&self.sysfs, "free_hugepages")?,
            read_knob(&self.sysfs, "resv_hugepages")?,
        ))
    }

    /// Pages Propel added and hasn't handed back (0 when nothing is recorded).
    pub fn grown(&self) -> u64 {
        std::fs::read_to_string(&self.grown_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    /// [`ensure_usable`] on the host's pool.
    pub fn ensure_usable(
        &self,
        need: impl Fn() -> u64,
        ram_promised: impl Fn() -> u64,
        slack: u64,
    ) -> Result<()> {
        ensure_usable(self, &need, &ram_promised, slack)
    }

    /// [`release`] on the host's pool.
    pub fn release(&self, keep: u64) {
        release(self, keep);
    }
}

impl PoolSys for Pool {
    fn total(&self) -> Result<u64> {
        Pool::total(self)
    }
    fn persistent(&self) -> Result<u64> {
        Pool::persistent(self)
    }
    fn usable(&self) -> Result<u64> {
        Pool::usable(self)
    }
    fn set_total(&self, n: u64) -> Result<()> {
        let p = self.sysfs.join("nr_hugepages");
        std::fs::write(&p, n.to_string()).map_err(|e| PropelError::io("write", &p, e))
    }
    fn grown(&self) -> u64 {
        Pool::grown(self)
    }
    fn set_grown(&self, n: u64) -> Result<()> {
        crate::fsx::write_atomic(&self.grown_file, n.to_string().as_bytes(), 0o644)
    }
    fn fixed(&self) -> bool {
        self.fixed
    }
    fn mem_available(&self) -> Option<u64> {
        // macOS compresses and swaps what doesn't fit, and ends nothing for it: no request waits
        // for RAM there, as no other program does.
        const ALWAYS_ENOUGH: u64 = 1 << 60;
        if cfg!(target_os = "macos") {
            return Some(ALWAYS_ENOUGH);
        }
        let text = std::fs::read_to_string(self.meminfo.as_ref()?).ok()?;
        crate::instance::mem_available(&text)
    }
    fn defragment(&self, how: Defragment) -> bool {
        static DROPPED: Mutex<Option<Instant>> = Mutex::new(None);
        let last = match how {
            Defragment::Compact => &COMPACTED,
            Defragment::DropCaches => &DROPPED,
        };
        self.vm.as_deref().is_some_and(|vm| {
            defragment_due(last, Instant::now(), self.defragment_every) && defragment(vm, how)
        })
    }
    fn ended(&self, short_of: Option<u64>) {
        *SHORT_OF.lock().unwrap_or_else(PoisonError::into_inner) = short_of;
    }
    fn compacting_helps(&self) {
        *COMPACTED.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
    fn compact_again(&self) -> bool {
        self.vm
            .as_deref()
            .is_some_and(|vm| defragment(vm, Defragment::Compact))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sysfs stand-in: plain files, so writing `nr_hugepages` grants nothing by itself.
    fn fake(total: u64, free: u64, resv: u64) -> (tempfile::TempDir, Pool) {
        let d = tempfile::tempdir().unwrap();
        let sysfs = d.path().join("sysfs");
        std::fs::create_dir(&sysfs).unwrap();
        for (f, v) in [
            ("nr_hugepages", total),
            ("free_hugepages", free),
            ("resv_hugepages", resv),
            ("surplus_hugepages", 0),
        ] {
            std::fs::write(sysfs.join(f), format!("{v}\n")).unwrap();
        }
        let pool = Pool {
            sysfs,
            grown_file: d.path().join("run/hugepages.grown"),
            fixed: false,
            meminfo: None,
            vm: None,
            defragment_every: DEFRAGMENT_EVERY,
        };
        (d, pool)
    }

    #[cfg(unix)]
    fn set(p: &Pool, f: &str, v: u64) {
        std::fs::write(p.sysfs.join(f), v.to_string()).unwrap();
    }

    #[test]
    fn arithmetic() {
        assert_eq!(PAGE_BYTES, 2 << 20);
        assert_eq!(pages_for_bytes(0), 0);
        assert_eq!(pages_for_bytes(1), 1);
        assert_eq!(pages_for_bytes(PAGE_BYTES * 3), 3);
        assert_eq!(usable(10, 4), 6);
        assert_eq!(usable(2, 4), 0, "never negative");
        assert_eq!(grow_target(100, 50, 40, 0), None, "already usable");
        assert_eq!(grow_target(100, 10, 40, 0), Some(130));
        assert_eq!(grow_target(100, 10, 40, 64), Some(194));
        assert_eq!(grow_target(0, 0, 3, 0), Some(3));
        assert_eq!(
            Pool::host(Path::new("/run/propel")).grown_file,
            Path::new("/run/propel/hugepages.grown")
        );
    }

    #[cfg(unix)]
    #[test]
    fn files_pages_counts_whole_pages_of_regular_files_only() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(files_pages(d.path()), 0);
        assert_eq!(files_pages(&d.path().join("missing")), 0);
        std::fs::File::create(d.path().join("a.mem"))
            .unwrap()
            .set_len(1024 * PAGE_BYTES)
            .unwrap();
        std::fs::File::create(d.path().join("b.mem.tmp"))
            .unwrap()
            .set_len(PAGE_BYTES + 1)
            .unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(d.path().join("a.mem"), d.path().join("link")).unwrap();
        assert_eq!(
            files_pages(d.path()),
            1024 + 2,
            "a directory or a symlink holds none"
        );
    }

    #[test]
    fn a_pool_with_room_is_left_alone() {
        let (_d, p) = fake(2048, 2048, 0);
        p.ensure_usable(|| 1024, || 0, 64).unwrap();
        assert_eq!(p.total().unwrap(), 2048);
        assert_eq!(p.grown(), 0);
        // A release hands back nothing it didn't grow: the administrator's pool stays.
        p.release(0);
        assert_eq!(p.total().unwrap(), 2048);
    }

    #[test]
    fn reserved_pages_are_taken() {
        let (_d, p) = fake(10, 10, 8);
        assert_eq!(p.usable().unwrap(), 2);
        let e = p.ensure_usable(|| 4, || 0, 0).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    }

    #[test]
    fn a_short_grant_is_capacity_exhausted_with_the_pool_restored() {
        // Plain files: the write "succeeds" but no page becomes free.
        let (_d, p) = fake(4, 0, 0);
        let e = p.ensure_usable(|| 3, || 0, 64).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
        assert!(e.to_string().contains("make only 71 of 71 2 MiB pages"), "{e}");
        assert_eq!(p.total().unwrap(), 4, "restored");
        assert_eq!(p.grown(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn grows_are_recorded_and_releases_hand_back_only_unused_grown_pages() {
        // `free_hugepages` linked to `nr_hugepages`: a write grants every page at once, and
        // `resv_hugepages` stands for the pages in use.
        let (_d, p) = fake(100, 0, 100);
        std::fs::remove_file(p.sysfs.join("free_hugepages")).unwrap();
        std::os::unix::fs::symlink("nr_hugepages", p.sysfs.join("free_hugepages")).unwrap();
        p.ensure_usable(|| 50, || 0, 0).unwrap();
        assert_eq!((p.total().unwrap(), p.grown()), (150, 50));
        // 30 of the grown pages are now in use (a hot file): only 20 go back.
        set(&p, "resv_hugepages", 130);
        p.release(0);
        assert_eq!((p.total().unwrap(), p.grown()), (130, 30));
        // Live instances' unconsumed promises stay usable: of 30 free grown pages, 10 go.
        set(&p, "resv_hugepages", 100);
        p.release(20);
        assert_eq!((p.total().unwrap(), p.grown()), (120, 20));
        p.release(0);
        assert_eq!((p.total().unwrap(), p.grown()), (100, 0), "back to the baseline");
        p.release(0);
        assert_eq!(p.total().unwrap(), 100);
    }

    #[cfg(unix)]
    #[test]
    fn a_vm_faulting_during_the_grow_is_not_a_short_grant() {
        // 100 pages in use; this admission needs 50 plus 40 a running VM was promised.
        let (_d, p) = fake(100, 0, 100);
        std::fs::remove_file(p.sysfs.join("free_hugepages")).unwrap();
        std::os::unix::fs::symlink("nr_hugepages", p.sysfs.join("free_hugepages")).unwrap();
        let calls = std::cell::Cell::new(0);
        let need = || {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                90
            } else {
                // While the pool grew, the VM faulted 30 of its 40 pages in: they left the free
                // count, and its promise shrank with them.
                set(&p, "resv_hugepages", 130);
                60
            }
        };
        p.ensure_usable(need, || 0, 0).unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!((p.total().unwrap(), p.usable().unwrap()), (190, 60));
    }

    #[test]
    fn unreadable_sysfs_is_an_error() {
        let p = Pool {
            sysfs: PathBuf::from("/nonexistent/hugepages"),
            grown_file: PathBuf::from("/nonexistent/grown"),
            fixed: false,
            meminfo: None,
            vm: None,
            defragment_every: DEFRAGMENT_EVERY,
        };
        assert!(p.total().is_err());
        assert!(p.usable().is_err());
        assert!(p.ensure_usable(|| 1, || 0, 0).is_err());
        assert_eq!(p.grown(), 0);
        p.release(0);
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("nr_hugepages"), "x").unwrap();
        let p = Pool {
            sysfs: d.path().to_path_buf(),
            grown_file: d.path().join("g"),
            fixed: false,
            meminfo: None,
            vm: None,
            defragment_every: DEFRAGMENT_EVERY,
        };
        assert!(p.total().unwrap_err().to_string().contains("nr_hugepages"));
    }

    /// A reset into a snapshot with 512 MiB more, on a machine short of RAM whose pool a build left pages in
    /// (the numbers of a run on GitHub): it may have those, and what the pool can still grow by. All that the old
    /// server was promised and hasn't touched stays there for it, beside what the kernel has reserved already.
    #[test]
    fn a_bigger_successor_takes_idle_pages_and_none_that_the_old_server_counts_on() {
        use crate::instance::{RamUse, Reservation, room_on};
        let of = |pages| Reservation::Hugepages { pages, fc_pid: None };
        let (old, new) = (of(1024), of(1280));
        // How much of the old one's memory is touched; what is available; the pool then, `None`: refused.
        for (touched, avail, pool) in [
            (1024, 1073, Some(3328)),
            (592, 1073, Some(3328 + 256)),
            // Without the slack.
            (592, 900, Some(3328 + 192)),
            (592, 890, None),
            (0, 1073, None),
        ] {
            let s = Sim::new(3328, 3328 - 496, Some(avail));
            let left = old.left(touched).0;
            let (more, ram) = old.lacks_for(touched, &new, false);
            assert_eq!((more, ram), (256, 0));
            let r = room_on(&s, &|| (left, 0), more, ram, RamUse::Guest4k);
            assert_eq!(r.is_ok(), pool.is_some(), "{touched} {avail}: {r:?}");
            assert_eq!(s.total.get(), pool.unwrap_or(3328), "{touched} {avail}");
            assert!(r.is_err() || s.usable().unwrap() >= more + left);
        }
    }

    #[test]
    fn a_static_pool_is_never_written_and_admits_what_is_free() {
        let (_d, mut p) = fake(100, 40, 10);
        p.fixed = true;
        p.ensure_usable(|| 30, || 0, 64).unwrap();
        let e = p.ensure_usable(|| 31, || 0, 64).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
        assert!(e.to_string().contains("static pool of 100"), "{e}");
        assert_eq!(p.total().unwrap(), 100, "never written");
        std::fs::create_dir_all(p.grown_file.parent().unwrap()).unwrap();
        std::fs::write(&p.grown_file, "50").unwrap();
        p.release(0);
        assert_eq!(p.total().unwrap(), 100, "nor shrunk");
        assert!(!Pool::host(Path::new("/run/propel")).fixed);
        assert!(!Pool::host(Path::new("/run/propel")).fixed);
    }

    /// A simulated pool: every write logged, `nr_hugepages` granted up to `max`.
    struct Sim {
        /// Those to stay: pages used beyond them are surplus.
        total: std::cell::Cell<u64>,
        used: std::cell::Cell<u64>,
        /// Pages taken right after the next read of the free count.
        racing: std::cell::Cell<u64>,
        max: std::cell::Cell<u64>,
        /// What `max` becomes once compacted, then with the caches dropped; `None`: the kernel
        /// takes no such request.
        defragmented: [Option<u64>; 2],
        /// Pages each further compaction adds to `max`, the last first; none left: it gains none.
        again: std::cell::RefCell<Vec<u64>>,
        grown: std::cell::Cell<u64>,
        avail: std::cell::Cell<Option<u64>>,
        /// What `avail` becomes once more than `max` was asked for: another program took it.
        avail_after: Option<u64>,
        log: std::cell::RefCell<Vec<String>>,
        /// What [`PoolSys::ended`] was told.
        ended: std::cell::RefCell<Vec<Option<u64>>>,
    }

    impl Sim {
        fn new(total: u64, used: u64, avail_mib: Option<u64>) -> Sim {
            Sim {
                total: total.into(),
                used: used.into(),
                racing: 0.into(),
                max: u64::MAX.into(),
                defragmented: [None; 2],
                again: Vec::new().into(),
                grown: 0.into(),
                avail: avail_mib.map(|m| m << 20).into(),
                avail_after: None,
                log: Vec::new().into(),
                ended: Vec::new().into(),
            }
        }
    }

    impl PoolSys for Sim {
        fn total(&self) -> Result<u64> {
            Ok(self.total.get().max(self.used.get()))
        }
        fn persistent(&self) -> Result<u64> {
            Ok(self.total.get())
        }
        fn usable(&self) -> Result<u64> {
            let free = self.total.get().saturating_sub(self.used.get());
            self.used.set(self.used.get() + self.racing.take());
            Ok(free)
        }
        fn set_total(&self, n: u64) -> Result<()> {
            self.log
                .borrow_mut()
                .push(format!("total {n} (grown {})", self.grown.get()));
            self.total.set(n.min(self.max.get()));
            if n > self.max.get() && self.avail_after.is_some() {
                self.avail.set(self.avail_after);
            }
            Ok(())
        }
        fn grown(&self) -> u64 {
            self.grown.get()
        }
        fn set_grown(&self, n: u64) -> Result<()> {
            self.log.borrow_mut().push(format!("grown {n}"));
            self.grown.set(n);
            Ok(())
        }
        fn fixed(&self) -> bool {
            false
        }
        fn mem_available(&self) -> Option<u64> {
            self.avail.get()
        }
        fn defragment(&self, how: Defragment) -> bool {
            self.log.borrow_mut().push(format!("{how:?}"));
            self.defragmented[how as usize]
                .inspect(|&m| self.max.set(m))
                .is_some()
        }
        fn compact_again(&self) -> bool {
            self.log.borrow_mut().push("again".into());
            let more = self.again.borrow_mut().pop().unwrap_or(0);
            self.max.set(self.max.get() + more);
            true
        }
        fn compacting_helps(&self) {
            self.log.borrow_mut().push("helps".into());
        }
        fn ended(&self, short_of: Option<u64>) {
            self.ended.borrow_mut().push(short_of);
        }
    }

    /// Memory in small pieces is told from none at all: only then are small pages of any help.
    #[test]
    fn a_refusal_says_whether_the_memory_is_there() {
        let refusal = |s: &Sim| {
            let e = ensure_usable(s, &|| 100, &|| 0, 0).unwrap_err();
            (
                in_pieces(&e),
                in_pieces(&e.noting("200 MiB for this server")),
                s.ended.take(),
            )
        };
        let s = Sim::new(0, 0, Some(8 << 10));
        s.max.set(40);
        let why = Some("the host could make only 40 of 100 2 MiB pages".to_owned());
        assert_eq!(refusal(&s), (why.clone(), why, vec![Some(100)]));
        // Too little memory, from the start or since then.
        assert_eq!(refusal(&Sim::new(0, 0, Some(200))), (None, None, vec![]));
        let mut s = Sim::new(0, 0, Some(8 << 10));
        s.max.set(40);
        s.defragmented = [Some(60), None];
        s.avail_after = Some(100 << 20);
        assert_eq!(refusal(&s), (None, None, vec![]));
        // Nor is it a pool set aside.
        let (_d, mut p) = fake(100, 40, 10);
        p.fixed = true;
        let e = p.ensure_usable(|| 31, || 0, 64).unwrap_err();
        assert_eq!(in_pieces(&e), None);
        assert_eq!(
            in_pieces(&PropelError::internal("the host could make only a mess")),
            None
        );

        // Once it can grow again, that is known.
        let s = Sim::new(0, 0, Some(8 << 10));
        ensure_usable(&s, &|| 100, &|| 0, 0).unwrap();
        assert_eq!(s.ended.take(), [None]);
    }

    #[test]
    fn a_pool_cant_grow_until_the_host_has_the_pieces() {
        assert!(short_still(100, 40, Some(59)));
        assert!(!short_still(100, 40, Some(60)));
        assert!(!short_still(100, 100, Some(0)), "another gave its pages back");
        assert!(short_still(100, 0, None), "nobody knows better");
    }

    #[test]
    fn a_record_past_the_pool_is_cut_to_it() {
        // A daemon killed between the record and the grow. (Cut to the pool, not to what Propel
        // really added: which of the 10 are an administrator's isn't known.)
        let s = Sim::new(10, 10, None);
        s.grown.set(2000);
        release(&s, 0);
        assert_eq!((s.total.get(), s.grown.get()), (10, 10));
        let s = Sim::new(0, 0, None);
        s.grown.set(1);
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (20, 20));
        release(&s, 0);
        assert_eq!((s.total.get(), s.grown.get()), (0, 0));
    }

    #[test]
    fn a_page_taken_as_the_pool_shrinks_is_handed_back_too() {
        let s = Sim::new(0, 0, None);
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        s.racing.set(1);
        release(&s, 0);
        assert_eq!((s.total().unwrap(), s.total.get(), s.grown.get()), (1, 0, 0));
        // Let go, it is gone: nothing on record claims a page of anyone else's.
        s.used.set(0);
        assert_eq!(s.total().unwrap(), 0);
        // Still in use at the next grow, it is taken back, so it counts as grown.
        s.used.set(1);
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (21, 21));
        s.used.set(0);
        release(&s, 0);
        assert_eq!((s.total().unwrap(), s.grown.get()), (0, 0));
    }

    #[test]
    fn the_pages_to_stay_leave_surplus_ones_out() {
        let (_d, p) = fake(10, 0, 0);
        assert_eq!(p.persistent().unwrap(), 10);
        std::fs::write(p.sysfs.join("surplus_hugepages"), "3").unwrap();
        assert_eq!((p.total().unwrap(), p.persistent().unwrap()), (10, 7));
        std::fs::remove_file(p.sysfs.join("surplus_hugepages")).unwrap();
        assert!(p.persistent().is_err());
    }

    /// The real kernel: a page taken between a release's read of the free count and its write
    /// is surplus then, and goes by itself once its user lets go.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root and a 2 MiB hugepage pool"]
    fn a_page_taken_as_the_pool_shrinks_is_handed_back_on_the_real_host() {
        /// One mapped, touched 2 MiB page.
        struct Page(*mut libc::c_void);
        impl Page {
            fn take() -> Page {
                // SAFETY: a fresh anonymous mapping of one hugepage, checked before its use.
                unsafe {
                    let p = libc::mmap(
                        std::ptr::null_mut(),
                        PAGE_BYTES as usize,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_HUGETLB | libc::MAP_HUGE_2MB,
                        -1,
                        0,
                    );
                    assert_ne!(p, libc::MAP_FAILED, "{}", std::io::Error::last_os_error());
                    p.cast::<u8>().write_volatile(1);
                    Page(p)
                }
            }
        }
        impl Drop for Page {
            fn drop(&mut self) {
                // SAFETY: the mapping `take` made.
                unsafe { libc::munmap(self.0, PAGE_BYTES as usize) };
            }
        }
        /// The host's pool, a page taken right after each read of its free count.
        struct Racing<'a>(&'a Pool, std::cell::RefCell<Option<Page>>);
        impl PoolSys for Racing<'_> {
            fn total(&self) -> Result<u64> {
                self.0.total()
            }
            fn persistent(&self) -> Result<u64> {
                self.0.persistent()
            }
            fn usable(&self) -> Result<u64> {
                let free = self.0.usable();
                self.1.borrow_mut().get_or_insert_with(Page::take);
                free
            }
            fn set_total(&self, n: u64) -> Result<()> {
                self.0.set_total(n)
            }
            fn grown(&self) -> u64 {
                self.0.grown()
            }
            fn set_grown(&self, n: u64) -> Result<()> {
                self.0.set_grown(n)
            }
            fn fixed(&self) -> bool {
                false
            }
            fn mem_available(&self) -> Option<u64> {
                None
            }
            fn defragment(&self, _: Defragment) -> bool {
                false
            }
            fn compact_again(&self) -> bool {
                false
            }
            fn compacting_helps(&self) {}
        }

        let d = tempfile::tempdir().unwrap();
        let p = Pool {
            fixed: false,
            ..Pool::host(d.path())
        };
        let surplus = || p.total().unwrap() - p.persistent().unwrap();
        let state = || (p.total().unwrap(), surplus(), p.grown());
        let (before, none, _) = state();
        assert_eq!(none, 0, "someone else's surplus pages");
        let free = p.usable().unwrap();
        p.ensure_usable(|| free + 4, || 0, 0).unwrap();
        assert_eq!(state(), (before + 4, 0, 4));
        let racing = Racing(&p, None.into());
        // Every free page, the administrator's too, so the shrink reaches the taken one.
        p.set_grown(before + 4).unwrap();
        release(&racing, 0);
        let used = before - free;
        assert_eq!(state(), (used + 1, 1, used));
        // A grow takes it back first: it is Propel's to hand back again.
        p.ensure_usable(|| 2, || 0, 0).unwrap();
        assert_eq!(state(), (used + 3, 0, used + 3));
        // Freed by itself once let go.
        release(&p, 0);
        assert_eq!(state(), (used + 1, 0, used + 1));
        p.set_total(used).unwrap();
        assert_eq!(surplus(), 1);
        drop(racing);
        assert_eq!((p.total().unwrap(), surplus()), (used, 0));
        p.set_total(before).unwrap();
    }

    #[test]
    fn a_fragmented_host_is_defragmented_gently_first_before_a_grow_is_refused() {
        let fragmented = |compacted, dropped| {
            let mut s = Sim::new(10, 10, None);
            s.max = 15.into();
            s.defragmented = [Some(compacted), Some(dropped)];
            s
        };
        let asked = |s: &Sim| -> Vec<String> {
            let log = s.log.borrow();
            let ways = log
                .iter()
                .filter(|l| Defragment::ALL.iter().any(|d| **l == format!("{d:?}")));
            ways.cloned().collect()
        };
        // Compacting is enough: nobody's page cache goes.
        let s = fragmented(u64::MAX, u64::MAX);
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (30, 20));
        assert_eq!(
            *s.log.borrow(),
            [
                "grown 20",
                "total 30 (grown 20)",
                "grown 5",
                "Compact",
                "grown 20",
                "total 30 (grown 20)",
                "helps",
                "grown 20"
            ]
        );
        // It isn't: the caches go rather than the request.
        let s = fragmented(20, u64::MAX);
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (30, 20));
        assert_eq!(asked(&s), ["Compact", "DropCaches"]);
        // Still short: refused, as restored as after one try.
        let s = fragmented(20, 29);
        let e = ensure_usable(&s, &|| 20, &|| 0, 0).unwrap_err();
        assert!(e.to_string().contains("make only 29 of 30 2 MiB pages"), "{e}");
        assert_eq!((s.total.get(), s.grown.get()), (10, 0));
        assert_eq!(asked(&s), ["Compact", "DropCaches"]);
        // A kernel that can't compact is still asked to drop its caches.
        let mut s = fragmented(0, u64::MAX);
        s.defragmented[0] = None;
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (30, 20));
        // With the room there, or the RAM short, it is never asked.
        let s = Sim::new(10, 10, None);
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        let t = Sim::new(10, 10, Some(512));
        ensure_usable(&t, &|| 20, &|| 0, 0).unwrap_err();
        assert!(asked(&s).is_empty() && asked(&t).is_empty());
    }

    #[test]
    fn an_admission_defragments_at_most_once_per_interval() {
        let last = Mutex::new(None);
        let t = Instant::now();
        // As the daemon decided ([`Policy::of`]).
        use crate::backing::BackingDecision;
        use propel_proto::api::MemoryBacking::{Hugetlb2m, Uffd4k};
        let only = BackingDecision::only(Hugetlb2m, "");
        let auto = BackingDecision {
            fallback: Some(Uffd4k),
            ..only.clone()
        };
        let of = |fixed, backing| {
            let p = Pool::treated(Path::new("/run/propel"), Policy::of(fixed, backing));
            (p.fixed, p.defragment_every)
        };
        assert_eq!(of(false, &only), (false, DEFRAGMENT_EVERY));
        assert_eq!(of(false, &auto), (false, DEFRAGMENT_SELDOM));
        assert_eq!(of(true, &only), (true, DEFRAGMENT_EVERY));
        let due = |after| defragment_due(&last, t + after, DEFRAGMENT_EVERY);
        assert!(due(Duration::ZERO));
        assert!(!due(Duration::ZERO));
        // Asking in vain doesn't put the next one off.
        assert!(!due(DEFRAGMENT_EVERY - Duration::from_millis(1)));
        assert!(due(DEFRAGMENT_EVERY));
        assert!(!due(DEFRAGMENT_EVERY + Duration::from_secs(1)));
    }

    #[test]
    fn spare_is_what_a_release_hands_back() {
        // 10 of the administrator's and 20 grown; 12 taken, 5 promised.
        let grown = |n| {
            let s = Sim::new(30, 12, None);
            s.grown.set(n);
            s
        };
        for (n, keep, want) in [(20, 5, 13), (20, 18, 0), (20, 99, 0), (4, 0, 4), (0, 0, 0)] {
            let s = grown(n);
            assert_eq!(spare(&s, keep), want, "{n} grown, {keep} kept");
            release(&s, keep);
            assert_eq!(s.total.get(), 30 - want, "{n} grown, {keep} kept");
            assert_eq!(spare(&s, keep), 0, "nothing left");
        }
        // At most what it is told, beside pages of the administrator's that are free too.
        let s = Sim::new(30, 2, None);
        s.grown.set(20);
        release_up_to(&s, 5, 8);
        assert_eq!((s.total.get(), s.grown.get()), (22, 12));
        // A record of more than the pool has is no page to give.
        assert_eq!(spare(&grown(50), 0), 18);
    }

    #[test]
    fn a_short_grow_goes_on_compacting_while_that_gains_pages() {
        let fragmented = |again: &[u64]| {
            let mut s = Sim::new(10, 10, None);
            s.max = 12.into();
            s.defragmented = [Some(18), Some(u64::MAX)];
            s.again = again.to_vec().into();
            s
        };
        let asked = |s: &Sim| -> Vec<String> {
            let log = s.log.borrow();
            let words = log.iter().filter(|l| !l.contains(' '));
            words.cloned().collect()
        };
        // 8 pages of 20, then 6, 4 and 2 more: nobody's page cache goes.
        let s = fragmented(&[2, 4, 6]);
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (30, 20));
        assert_eq!(asked(&s), ["Compact", "again", "again", "again", "helps"]);
        // What is granted is on record before each pass.
        let log = s.log.borrow().join(", ");
        assert!(log.contains("grown 8, again, grown 20") && log.contains("grown 18, again, grown 20"));
        // Once a pass gains nothing, the caches go.
        let s = fragmented(&[6]);
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (30, 20));
        assert_eq!(asked(&s), ["Compact", "again", "again", "DropCaches", "helps"]);
        // Another program takes RAM as the grow comes back short: enough is left for the 20 without
        // the slack (8 pages beside the 512 MiB), then not even for those.
        let shrinking = |after_mib: u64| {
            let mut s = fragmented(&[]);
            s.avail = Some(4 << 30).into();
            s.avail_after = Some(after_mib << 20);
            s.defragmented = [Some(u64::MAX), None];
            s
        };
        let s = shrinking(512 + 2 * 18);
        ensure_usable(&s, &|| 20, &|| 0, 8).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (30, 20));
        let s = shrinking(512 + 2 * 17);
        let e = ensure_usable(&s, &|| 20, &|| 0, 8).unwrap_err();
        assert_eq!((s.total.get(), s.grown.get()), (10, 0));
        // What the pool could have grown to counts: one page is missing, not the 18 not granted.
        assert!(
            matches!(
                &e,
                PropelError::CapacityExhausted {
                    need: 20,
                    available: 19,
                    ..
                }
            ),
            "{e:?}"
        );
        assert!(
            e.to_string().starts_with("capacity exhausted: memory needs "),
            "{e}"
        );
        assert!(asked(&s).is_empty(), "nothing is compacted for it");
        // Out of time, though each pass still gains: refused in the end, and restored.
        let mut s = fragmented(&vec![1; 2_000_000]);
        s.defragmented = [Some(13), None];
        let began = Instant::now();
        let e = ensure_usable(&s, &|| 10_000_000, &|| 0, 0).unwrap_err();
        assert!(began.elapsed() >= DEFRAGMENT_FOR && !s.again.borrow().is_empty());
        assert!(e.to_string().contains("could make only "), "{e}");
        assert_eq!((s.total.get(), s.grown.get()), (10, 0));
        assert!(!asked(&s).contains(&"helps".to_owned()));
    }

    #[test]
    fn the_kernel_drops_its_caches_only_when_asked_to() {
        let d = tempfile::tempdir().unwrap();
        let read = |f: &str| std::fs::read_to_string(d.path().join(f)).ok();
        assert!(defragment(d.path(), Defragment::Compact));
        assert_eq!(
            (read("drop_caches"), read("compact_memory").as_deref()),
            (None, Some("1"))
        );
        assert!(defragment(d.path(), Defragment::DropCaches));
        assert_eq!(read("drop_caches").as_deref(), Some("3"));
        let (_d, p) = fake(0, 0, 0);
        for how in Defragment::ALL {
            assert!(!defragment(&d.path().join("missing"), how));
            assert!(!p.defragment(how), "a stand-in never touches the host");
        }
        assert_eq!(
            Pool::host(Path::new("/run/propel")).vm.as_deref(),
            Some(Path::new(PROC_VM))
        );
    }

    #[test]
    fn grows_leave_what_4k_guests_were_promised_plus_the_headroom() {
        // 10 pages = 20 MiB out of 1000 MiB leaves 980: enough for 468 promised + 512.
        assert!(grow_leaves_ram(1000 << 20, 10, 468 << 20));
        assert!(!grow_leaves_ram(1000 << 20, 10, 469 << 20));
        assert!(!grow_leaves_ram(10 << 20, 10, 0), "never underflows");
    }

    #[test]
    fn a_grow_that_would_eat_promised_ram_is_refused_untouched() {
        // 2048 MiB available; 1024 promised + 512 headroom leave 512 MiB = 256 pages to grow.
        let s = Sim::new(100, 100, Some(2048));
        let e = ensure_usable(&s, &|| 300, &|| 1024 << 20, 0).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
        assert_eq!(
            e.to_string(),
            "capacity exhausted: memory needs 600 MiB, 512 MiB available"
        );
        assert_eq!((s.total.get(), s.grown.get()), (100, 0));
        assert!(s.log.borrow().is_empty(), "nothing written");
        // Free pages count beside those. Freeing what is missing is enough, in either form: 44
        // pages more in the pool, or their RAM.
        let short = |total, avail| {
            let s = Sim::new(total, 100, Some(avail));
            match ensure_usable(&s, &|| 310, &|| 1024 << 20, 0) {
                Ok(()) => None,
                Err(PropelError::CapacityExhausted { need, available, .. }) => Some((need, available)),
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(short(110, 2048), Some((310, 266)));
        assert_eq!(short(110 + 43, 2048), Some((310, 309)));
        assert_eq!(short(110 + 44, 2048), None);
        assert_eq!(short(110, 2048 + 88), None);
        // Less RAM than the floor already: nothing can be grown.
        assert_eq!(short(110, 1000), Some((310, 10)));
        // What fits is granted.
        ensure_usable(&s, &|| 256, &|| 1024 << 20, 0).unwrap();
        assert_eq!((s.total.get(), s.grown.get()), (356, 256));
    }

    #[test]
    fn the_slack_goes_before_a_grow_is_refused_over_ram() {
        let s = Sim::new(0, 0, Some(450 + 512));
        // 200 pages (400 MiB) fit in the 450 MiB past the headroom; 264 (528 MiB) don't.
        ensure_usable(&s, &|| 200, &|| 0, 64).unwrap();
        assert_eq!(s.total.get(), 200);
        // Unknown `MemAvailable`: the slack stays.
        let s = Sim::new(0, 0, None);
        ensure_usable(&s, &|| 200, &|| u64::MAX / 2, 64).unwrap();
        assert_eq!(s.total.get(), 264);
    }

    #[test]
    fn grown_pages_are_recorded_before_the_pool_grows_and_trimmed_to_the_grant() {
        let mut s = Sim::new(10, 10, None);
        s.max = 15.into();
        let e = ensure_usable(&s, &|| 20, &|| 0, 0).unwrap_err();
        assert!(
            e.to_string()
                .contains("the host could make only 15 of 30 2 MiB pages"),
            "{e}"
        );
        assert_eq!(
            *s.log.borrow(),
            [
                "grown 20",
                "total 30 (grown 20)",
                "grown 5",
                "Compact",
                "grown 5",
                "DropCaches",
                "total 10 (grown 5)",
                "grown 0"
            ],
            "recorded first, restored on a short grant"
        );
        s.max = u64::MAX.into();
        s.log.borrow_mut().clear();
        ensure_usable(&s, &|| 20, &|| 0, 0).unwrap();
        assert_eq!(*s.log.borrow(), ["grown 20", "total 30 (grown 20)", "grown 20"]);
    }

    #[test]
    fn the_hosts_mem_available_comes_from_meminfo() {
        let (d, mut p) = fake(0, 0, 0);
        if cfg!(target_os = "macos") {
            assert!(
                PoolSys::mem_available(&p) > Some(1 << 50),
                "no request waits for RAM"
            );
            return;
        }
        assert_eq!(PoolSys::mem_available(&p), None);
        let mi = d.path().join("meminfo");
        std::fs::write(&mi, "MemTotal: 8000000 kB\nMemAvailable: 4096 kB\n").unwrap();
        p.meminfo = Some(mi);
        assert_eq!(PoolSys::mem_available(&p), Some(4 << 20));
        p.meminfo = Some(d.path().join("missing"));
        assert_eq!(PoolSys::mem_available(&p), None);
    }
}
