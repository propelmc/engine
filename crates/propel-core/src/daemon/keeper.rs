//! The memory keeper: what the daemon's hot tiers may hold of the host's RAM while nothing uses
//! them. A hot tier is a cache (a restore re-warms an evicted one from its disk tier), and on
//! 2 MiB pages the kernel can neither reclaim nor swap it: what it holds for nothing, the host's
//! other programs go without. So the daemon looks every few seconds, and drops idle hot tiers
//! whose disk tier is ready, the longest unused first:
//!
//! - one unused for [`IDLE_FOR`];
//! - while the host is short of memory ([`Limits::short_by`]: too little `MemAvailable`, or less
//!   than plenty while programs stall on memory), whoever took it, until there is room again;
//! - beyond the cache's share of the host's RAM ([`Limits::cache`]), but for the one used last.
//!
//! One whose client said it no longer needs it (`POST /v1/snapshots/{id}/cool`) goes at once, or here
//! as soon as its disk tier is written ([`unwanted`]).
//!
//! Neither a short host nor the share takes a tier used within [`GRACE`]: between a server's end and
//! the next one's start its tier is idle, yet wanted at once. Likewise the 2 MiB pages an ended
//! instance left in the pool for the next one go back after [`GRACE`] with nothing running, sooner
//! only when memory is scarce ([`Limits::scarce`]): a short host is a fragmented one too, where the
//! pool may not grow back, and the next reload would be refused.
//!
//! The same thread prunes the store now and then ([`PRUNE_EVERY`], [`crate::snapshots::prune_unasked`]):
//! clients make snapshots by the dozen, and not all of them ever ask for a prune.
//!
//! This module decides, over plain values and a monotonic clock; the supervisor looks, and drops
//! ([`crate::snapshots::hot_tiers`], [`crate::snapshots::evict_idle`]). Requests short of room still
//! evict by themselves ([`crate::snapshots::evict_one_for`]). A static pool is left alone: its
//! pages are an administrator's, set aside for Propel, and dropping a tier frees nothing.

use crate::snapshots::HotTierNow;
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// How long an unused hot tier is kept.
pub const IDLE_FOR: Duration = Duration::from_secs(600);
/// How long a hot tier is kept after its last use unless its client gave it up, and the pages of an ended
/// instance unless memory is scarce.
pub const GRACE: Duration = Duration::from_secs(30);
/// How often the host's memory is read.
pub const LOOK_EVERY: Duration = Duration::from_secs(2);
/// How often the hot tiers are looked at while the host's memory gives no reason to.
pub const TEND_EVERY: Duration = Duration::from_secs(10);
/// When the store is first pruned after the daemon's start: not among the first requests.
pub const PRUNE_FIRST: Duration = Duration::from_secs(5 * 60);
/// How often the store is pruned.
pub const PRUNE_EVERY: Duration = Duration::from_secs(6 * 3600);
/// When it is tried again after something was using the store.
pub const PRUNE_AGAIN: Duration = Duration::from_secs(10 * 60);
/// The share of the last 10 s some program stalled on memory (the kernel's `some avg10`, in
/// percent) from which the host counts as struggling.
pub const STALLING: f64 = 10.0;
/// Room made beyond what was missing, so the next few MiB don't start it over.
const RELIEF: u64 = 512 << 20;

/// The host's memory, as last read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Memory {
    /// `MemAvailable`, in bytes.
    pub available: u64,
    /// `some avg10` of `/proc/pressure/memory` (0 on a kernel without it).
    pub stalled: f64,
}

impl Memory {
    /// From `/proc/meminfo` and `/proc/pressure/memory` (when the kernel has it).
    pub fn parse(meminfo: &str, pressure: Option<&str>) -> Option<Memory> {
        Some(Memory {
            available: crate::instance::mem_available(meminfo)?,
            stalled: pressure.and_then(some_avg10).unwrap_or(0.0),
        })
    }

    /// With `bytes` of it taken.
    pub fn without(self, bytes: u64) -> Memory {
        Memory {
            available: self.available.saturating_sub(bytes),
            ..self
        }
    }
}

/// The `some` line's `avg10` of a pressure file.
fn some_avg10(pressure: &str) -> Option<f64> {
    let line = pressure.lines().find_map(|l| l.strip_prefix("some "))?;
    line.split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// What the host's size allows, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// `MemAvailable` the cache leaves to everything else: a fifth of the RAM, from an
    /// admission's headroom up to 4 GiB.
    pub reserve: u64,
    /// What idle hot tiers may hold together: three tenths of the RAM. Two of 2 GiB fit a 16 GB
    /// host, which has a little less than 16 GiB.
    pub cache: u64,
}

impl Limits {
    /// For a host of `total` bytes of RAM.
    pub fn of(total: u64) -> Limits {
        Limits {
            reserve: (total / 5).clamp(crate::instance::RAM_HEADROOM_MIB << 20, 4 << 30),
            cache: total / 10 * 3,
        }
    }

    /// How much the host is short of, 0 when it isn't: below the reserve, or below twice that
    /// while programs stall on memory. `MemAvailable` alone misses a host that swaps, or that
    /// keeps reading back the files it just dropped; a stall alone proves nothing (growing the
    /// hugepage pool makes some).
    pub fn short_by(&self, m: Memory) -> u64 {
        let want = if m.stalled >= STALLING {
            self.reserve * 2
        } else {
            self.reserve
        };
        if m.available >= want {
            return 0;
        }
        want + RELIEF - m.available
    }

    /// Whether the host has less than half of what makes it short: then even what the next reload
    /// needs goes.
    pub fn scarce(&self, m: Memory) -> bool {
        let half = Limits {
            reserve: self.reserve / 2,
            ..*self
        };
        half.short_by(m) > 0
    }
}

/// Why a hot tier is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Unused for [`IDLE_FOR`].
    Unused,
    /// The host is short of memory.
    Short,
    /// The cache holds more than its share.
    Share,
    /// Its client said so ([`unwanted`]).
    Unwanted,
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Why::Unused => write!(f, "unused for {} min", IDLE_FOR.as_secs() / 60),
            Why::Short => f.write_str("the host is short of memory"),
            Why::Share => f.write_str("idle hot tiers hold more than their share of the RAM"),
            Why::Unwanted => f.write_str("its client no longer needs it"),
        }
    }
}

/// What the last look saw of a hot tier.
#[derive(Debug, Clone, Copy)]
struct Seen {
    idle: bool,
    /// Its snapshot's last use on record: one that moved means it was used between two looks.
    used: Timestamp,
    /// Idle since this look: the first that found it so, or that found a newer use.
    since: Instant,
}

/// Of the hot tiers clients no longer need and that couldn't go at once (`asked`: the snapshot, and
/// its last use then), those that can now. One used since, or gone, is forgotten: whoever used it
/// may want it again.
pub fn unwanted(asked: &mut BTreeMap<String, Timestamp>, tiers: &[HotTierNow]) -> Vec<String> {
    let find = |id: &str| tiers.iter().find(|t| t.id == id);
    asked.retain(|id, used| find(id).is_some_and(|t| t.used == *used));
    let can_go = asked.keys().filter(|id| find(id).is_some_and(|t| t.idle));
    can_go.cloned().collect()
}

/// Remembers, from look to look, since when each hot tier is idle. Not from the snapshot's record:
/// that is its last *restore*, hours before its server ends.
#[derive(Debug)]
pub struct Keeper {
    limits: Limits,
    /// The hot tiers the last look found.
    seen: BTreeMap<String, Seen>,
}

impl Keeper {
    pub fn new(limits: Limits) -> Keeper {
        Keeper {
            limits,
            seen: BTreeMap::new(),
        }
    }

    /// Whether the host is short of memory ([`Limits::short_by`]).
    pub fn is_short(&self, mem: Memory) -> bool {
        self.limits.short_by(mem) > 0
    }

    /// Whether the host is nearly out of memory ([`Limits::scarce`]).
    pub fn is_scarce(&self, mem: Memory) -> bool {
        self.limits.scarce(mem)
    }

    /// The hot tiers of `tiers` (all there are) to drop now, in order.
    pub fn tend(&mut self, tiers: &[HotTierNow], mem: Memory, now: Instant) -> Vec<(String, Why)> {
        self.seen.retain(|id, _| tiers.iter().any(|t| t.id == *id));
        let mut idle: Vec<(Duration, &HotTierNow)> = Vec::new();
        for t in tiers {
            let fresh = Seen {
                idle: t.idle,
                used: t.used,
                since: now,
            };
            let seen = self.seen.entry(t.id.clone()).or_insert(fresh);
            if !(seen.idle && t.idle && seen.used == t.used) {
                *seen = fresh;
            }
            if t.idle {
                idle.push((now.saturating_duration_since(seen.since), t));
            }
        }
        // The longest unused first.
        idle.sort_by(|(a, ta), (b, tb)| b.cmp(a).then_with(|| ta.used.cmp(&tb.used)));
        let mut short = self.limits.short_by(mem);
        let mut held: u64 = idle.iter().map(|(_, t)| t.bytes).sum();
        let last = idle.len().saturating_sub(1);
        let mut drop = Vec::new();
        for (i, (unused, t)) in idle.into_iter().enumerate() {
            let why = if unused >= IDLE_FOR {
                Why::Unused
            } else if unused < GRACE {
                // So are all after it.
                break;
            } else if short > 0 {
                Why::Short
            } else if held > self.limits.cache && i < last {
                Why::Share
            } else {
                break;
            };
            short = short.saturating_sub(t.bytes);
            held -= t.bytes;
            drop.push((t.id.clone(), why));
        }
        drop
    }

    /// Whether the pool's spare pages (grown by Propel, held by nothing) go back now: kept for
    /// the next instance or hot tier while an instance or a build runs (`quiet` is `None`) and
    /// until the last one has been over for [`GRACE`], unless memory is scarce.
    pub fn hands_back(&self, quiet: Option<Duration>, mem: Memory) -> bool {
        self.is_scarce(mem) || quiet.is_some_and(|q| q >= GRACE)
    }

    /// Hot tier `id`, said to go, stayed (something took it, or it couldn't be dropped): tried
    /// again as if it was used `now`, not at every look.
    pub fn stayed(&mut self, id: &str, now: Instant) {
        if let Some(s) = self.seen.get_mut(id) {
            s.since = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const CALM: Memory = Memory {
        available: 64 * GIB,
        stalled: 0.0,
    };

    fn tier(id: &str, idle: bool) -> HotTierNow {
        HotTierNow {
            id: id.into(),
            bytes: 2 * GIB,
            idle,
            used: Timestamp::UNIX_EPOCH,
        }
    }

    /// A 16 GiB host: 3.2 GiB reserved, 4.8 GiB of cache (two tiers).
    fn keeper() -> Keeper {
        Keeper::new(Limits::of(16 * GIB))
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn dropped(v: &[(String, Why)]) -> Vec<(&str, Why)> {
        v.iter().map(|(id, w)| (id.as_str(), *w)).collect()
    }

    #[test]
    fn limits_follow_the_hosts_size() {
        let of = |gib: u64| {
            let l = Limits::of(gib * GIB);
            (l.reserve >> 20, l.cache >> 20)
        };
        assert_eq!(of(2), (512, 614), "never under an admission's headroom");
        assert_eq!(of(6), (1228, 1843));
        assert_eq!(of(16), (3276, 4915));
        assert_eq!(of(64), (4096, 19660), "nor more than a desktop needs");
    }

    #[test]
    fn the_hosts_memory_is_read_from_proc() {
        let mi = "MemTotal: 16000000 kB\nMemAvailable:    4096 kB\n";
        let psi = "some avg10=12.34 avg60=1.00 avg300=0.10 total=1\nfull avg10=9.99 avg60=0.00 avg300=0.00 total=1\n";
        let m = |available, stalled| Some(Memory { available, stalled });
        assert_eq!(Memory::parse(mi, Some(psi)), m(4 << 20, 12.34));
        assert_eq!(Memory::parse(mi, None), m(4 << 20, 0.0), "a kernel without PSI");
        for odd in ["", "full avg10=1.0", "some avg60=1.0", "some avg10=x"] {
            assert_eq!(Memory::parse(mi, Some(odd)), m(4 << 20, 0.0), "{odd:?}");
        }
        assert_eq!(Memory::parse("MemTotal: 1 kB\n", None), None);
        assert_eq!(CALM.without(GIB).available, 63 * GIB);
        assert_eq!(CALM.without(65 * GIB).available, 0);
    }

    #[test]
    fn a_host_is_short_below_its_reserve_or_stalling_without_plenty() {
        let l = Limits {
            reserve: 3 * GIB,
            cache: 0,
        };
        let by = |available, stalled| l.short_by(Memory { available, stalled });
        assert_eq!(by(3 * GIB, 0.0), 0);
        assert_eq!(by(3 * GIB - 1, 0.0), RELIEF + 1, "with some relief");
        // Stalling counts while there isn't plenty, and alone proves nothing.
        assert_eq!(by(4 * GIB, STALLING - 0.1), 0);
        assert_eq!(by(4 * GIB, STALLING), 2 * GIB + RELIEF);
        assert_eq!(by(6 * GIB, 90.0), 0);
    }

    #[test]
    fn an_unwanted_tier_goes_once_it_can_unless_it_was_used_since() {
        let then = Timestamp::UNIX_EPOCH;
        let used = |t: HotTierNow| HotTierNow {
            used: then + jiff::SignedDuration::from_secs(1),
            ..t
        };
        let ask = |ids: &[&str]| -> BTreeMap<_, _> { ids.iter().map(|i| ((*i).to_owned(), then)).collect() };
        let mut asked = ask(&["gone", "idle", "pending", "used"]);
        let tiers = [
            tier("idle", true),
            tier("pending", false),
            used(tier("used", true)),
            tier("other", true),
        ];
        assert_eq!(unwanted(&mut asked, &tiers), ["idle"]);
        assert_eq!(asked, ask(&["idle", "pending"]), "the others are forgotten");
        assert_eq!(unwanted(&mut asked, &[tier("pending", true)]), ["pending"]);
    }

    #[test]
    fn a_tier_goes_once_unused_long_enough_counted_from_its_last_server() {
        let (mut k, t) = (keeper(), Instant::now());
        assert!(k.tend(&[tier("a", false)], CALM, t).is_empty());
        // Three hours later its server is still there; then it ends.
        let end = t + secs(3 * 3600);
        assert!(k.tend(&[tier("a", false)], CALM, end - secs(1)).is_empty());
        assert!(k.tend(&[tier("a", true)], CALM, end).is_empty());
        assert!(
            k.tend(&[tier("a", true)], CALM, end + IDLE_FOR - secs(1))
                .is_empty()
        );
        let d = k.tend(&[tier("a", true)], CALM, end + IDLE_FOR);
        assert_eq!(dropped(&d), [("a", Why::Unused)]);
        // Gone, and back: it counts anew.
        assert!(k.tend(&[], CALM, end + IDLE_FOR).is_empty());
        let back = end + IDLE_FOR * 2;
        assert!(k.tend(&[tier("a", true)], CALM, back).is_empty());
    }

    #[test]
    fn a_tier_that_stayed_is_tried_again_later() {
        let (mut k, t) = (keeper(), Instant::now());
        k.tend(&[tier("a", true)], CALM, t);
        let now = t + IDLE_FOR;
        assert_eq!(k.tend(&[tier("a", true)], CALM, now).len(), 1);
        k.stayed("a", now);
        k.stayed("gone", now);
        assert!(k.tend(&[tier("a", true)], CALM, now + TEND_EVERY).is_empty());
        assert_eq!(k.tend(&[tier("a", true)], CALM, now + IDLE_FOR).len(), 1);
    }

    #[test]
    fn a_use_between_two_looks_counts() {
        let (mut k, t) = (keeper(), Instant::now());
        assert!(k.tend(&[tier("a", true)], CALM, t).is_empty());
        let used = HotTierNow {
            used: Timestamp::UNIX_EPOCH + jiff::SignedDuration::from_secs(1),
            ..tier("a", true)
        };
        let now = t + IDLE_FOR;
        assert!(k.tend(std::slice::from_ref(&used), CALM, now).is_empty());
        assert!(k.tend(std::slice::from_ref(&used), CALM, now + GRACE).is_empty());
        assert_eq!(k.tend(&[used], CALM, now + IDLE_FOR).len(), 1);
    }

    #[test]
    fn a_short_host_gets_back_what_it_lacks_the_longest_unused_first() {
        let (mut k, t) = (keeper(), Instant::now());
        let all = |b, c| [tier("a", true), tier("b", b), tier("c", c), tier("live", false)];
        k.tend(&all(false, false), CALM, t);
        let low = |available| Memory {
            available,
            stalled: 0.0,
        };
        // Within the grace, a reload's gap: nothing but what was unused before.
        let now = t + GRACE;
        let d = k.tend(&all(true, false), low(GIB), now);
        assert_eq!(dropped(&d), [("a", Why::Short)]);
        // 1 GiB of 3.2 and the relief: two tiers cover it, the last one stays.
        let now = t + GRACE * 2;
        k.tend(&all(true, true), CALM, now - secs(1));
        let d = k.tend(&all(true, true), low(GIB), now);
        assert_eq!(dropped(&d), [("a", Why::Short), ("b", Why::Short)]);
        // Less missing, less goes; nothing in use ever does.
        let d = k.tend(&all(true, true), low(3 * GIB), now);
        assert_eq!(dropped(&d), [("a", Why::Short)]);
        // All of it wouldn't be enough.
        let dire = Memory {
            available: 0,
            stalled: 50.0,
        };
        let d = k.tend(&all(true, true), dire, now);
        assert_eq!(d.len(), 2, "c was still in use a moment ago: {d:?}");
        let d = k.tend(&all(true, true), dire, now + GRACE);
        assert_eq!(d.len(), 3, "{d:?}");
    }

    #[test]
    fn the_cache_keeps_to_its_share_but_for_the_tier_used_last() {
        let (mut k, t) = (keeper(), Instant::now());
        let three = [tier("a", true), tier("b", true), tier("c", true)];
        k.tend(&three[..1], CALM, t);
        k.tend(&three[..2], CALM, t + secs(1));
        k.tend(&three, CALM, t + secs(2));
        assert!(k.tend(&three, CALM, t + GRACE - secs(1)).is_empty(), "the grace");
        let d = k.tend(&three, CALM, t + secs(2) + GRACE);
        assert_eq!(dropped(&d), [("a", Why::Share)], "two fit");
        // A host whose share is less than one tier still keeps the last.
        let mut k = Keeper::new(Limits::of(6 * GIB));
        k.tend(&three[..1], CALM, t);
        k.tend(&three[..2], CALM, t + secs(1));
        let d = k.tend(&three[..2], CALM, t + GRACE * 2);
        assert_eq!(dropped(&d), [("a", Why::Share)]);
        assert!(k.tend(&three[1..2], CALM, t + GRACE * 3).is_empty());
    }

    #[test]
    fn an_ended_instances_pages_go_back_once_nothing_runs() {
        let k = keeper();
        assert!(!k.hands_back(None, CALM), "kept for the next one while any runs");
        assert!(!k.hands_back(Some(GRACE - secs(1)), CALM), "and a while after");
        assert!(k.hands_back(Some(GRACE), CALM));
        // A short host waits for them too: it may not give them again. One out of memory doesn't.
        let (low, out) = (CALM.without(62 * GIB), CALM.without(63 * GIB));
        assert!(k.is_short(low) && !k.is_short(CALM));
        assert!(!k.hands_back(None, low) && !k.hands_back(Some(secs(0)), low));
        assert!(k.hands_back(None, out) && k.hands_back(Some(secs(0)), out));
    }

    #[test]
    fn reasons_read_as_a_log_line_needs_them() {
        assert_eq!(Why::Unused.to_string(), "unused for 10 min");
        assert!(Why::Short.to_string().contains("short of memory"));
        assert!(Why::Share.to_string().contains("share"));
    }
}
