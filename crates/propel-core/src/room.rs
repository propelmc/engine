//! How much of its memory a server counts with ([`RoomPolicy`], `serve --room`): the one place that
//! decides it, for every admission, whichever way servers are counted.
//!
//! A server in ordinary memory (4 KiB pages: `file-4k`, `uffd-4k`) takes its memory as it uses it, and
//! an idle one uses a fraction. `MemAvailable` lacks what it has taken, so what has to be promised to
//! it besides is what it may still take before the daemon can do something about it, by starting nothing
//! more:
//!
//! | | `expected` | `full` |
//! |---|---|---|
//! | room to grow ([`to_grow`]) | a quarter of its memory, at least 256 MiB, at most what is left up to its limit | what is left up to its limit |
//! | what its start is known to load ([`Loads`]) | until it has it or its server answers (over a network: until it has it) | (within its limit) |
//! | the holes of a hot file ([`of_holes`]) | for each server on it, as much as its room to grow | all of them |
//!
//! So more servers fit than their limits add up to, and all of them together can outgrow the host. What
//! holds is: *all that were counted at the last admission can take what they were counted with, all at
//! once, and the headroom stays free* (the host model checks it, `hostmodel`). What a server takes
//! beyond that comes from what is free by then. When little is ([`Watch`]), the daemon says so, and has
//! started nothing for a while already; when nothing is, the kernel ends a build or a server, never the
//! daemon ([`crate::oom`]).
//!
//! **Always whole**, either way: servers in 2 MiB pages (one dies at once on an empty pool, however
//! much RAM there is), gVisor sandboxes (`runsc restore` loads all of it), and what is known to
//! be needed: builds, dumps, hot files being written.

use crate::instance::Reservation;
use propel_proto::api::{MemoryBacking, RoomPolicy};

/// The least a server gets to grow by: what one of any size takes in its first minutes, idle.
pub const LEAST_TO_GROW: u64 = 256 << 20;

/// With less than this available ([`Watch`]) the kernel may soon have to end something.
pub const SHORT_BELOW: u64 = 256 << 20;
/// With this much it is over: what every admission leaves free.
pub const OVER_FROM: u64 = crate::instance::RAM_HEADROOM_MIB << 20;

/// What a start is known to take right away, besides the room to grow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Loads {
    /// Nothing: it maps a hot file that is there already, and copies what it changes.
    #[default]
    Nothing,
    /// So many bytes: its snapshot's memory, loaded into memory of its own (a wake, a restore from
    /// an object store).
    Bytes(u64),
    /// Its whole memory: a cold boot, whose guest kernel clears every page it has.
    Whole,
}

impl Loads {
    /// A restore on `backing` of a snapshot with `nonzero` bytes that aren't zero (0 where that isn't
    /// known): it maps them, or gets a copy of its own.
    pub fn of_restore(backing: MemoryBacking, nonzero: u64) -> Loads {
        match (backing, nonzero) {
            (MemoryBacking::File4k | MemoryBacking::Hugetlb2m, _) => Loads::Nothing,
            (MemoryBacking::Uffd4k | MemoryBacking::Memfd, 0) => Loads::Whole,
            (MemoryBacking::Uffd4k | MemoryBacking::Memfd, n) => Loads::Bytes(n),
        }
    }

    fn bytes(self, limit: u64) -> u64 {
        match self {
            Loads::Nothing => 0,
            Loads::Bytes(n) => n.min(limit),
            Loads::Whole => limit,
        }
    }
}

/// How a server gets `m`'s memory from a daemon whose backing is `mode`, and what its start loads of it: `hot`,
/// there is a hot file here. Without one its memory is only in an object store, and comes through the UFFD
/// handler, whatever the backing.
pub fn of_restore(mode: MemoryBacking, hot: bool, m: &crate::manifest::Manifest) -> (MemoryBacking, Loads) {
    let backing = if hot { mode } else { MemoryBacking::Uffd4k };
    (backing, Loads::of_restore(backing, m.artifacts.mem.nonzero_bytes))
}

/// What a server of `limit` bytes may grow by: a quarter of them, at least [`LEAST_TO_GROW`].
pub fn to_grow(limit: u64) -> u64 {
    (limit / 4).max(LEAST_TO_GROW).min(limit)
}

/// What a server of `limit` bytes, counted as expected, is still promised once it has taken `used`:
/// what its start still has to load, and the room to grow, up to its limit.
pub fn promised(limit: u64, loads: u64, used: u64) -> u64 {
    (loads.saturating_sub(used) + to_grow(limit)).min(limit.saturating_sub(used))
}

/// What a server of `mem_mib` on `backing` holds against the host's capacity, whose start `loads`.
pub fn of_server(room: RoomPolicy, backing: MemoryBacking, mem_mib: u32, loads: Loads) -> Reservation {
    let bytes = u64::from(mem_mib) << 20;
    match backing {
        MemoryBacking::Hugetlb2m => Reservation::Hugepages {
            pages: crate::backing::pages_for(mem_mib.into()),
            fc_pid: None,
        },
        MemoryBacking::Memfd => Reservation::Sandbox { bytes, pid: None },
        MemoryBacking::Uffd4k | MemoryBacking::File4k => match room {
            RoomPolicy::Full => Reservation::Ram { bytes, fc_pid: None },
            RoomPolicy::Expected => Reservation::Server {
                bytes,
                loads: loads.bytes(bytes),
                fc_pid: None,
            },
        },
    }
}

/// What the `holes` of a hot file of `len` bytes are promised, that the servers holding `servers` map. A
/// server that reads or writes in one takes RAM for the file beside its own (the kernel fills the file
/// first, 2 MiB at a time), and what one filled is there for all. So each may fill as much of the file as it
/// may grow by itself, all of them in different places, and no more than there is. Without a server nobody
/// fills any.
///
/// That a server fills no more than it grows is an assumption: one that writes a little in very many places
/// fills 2 MiB for each, and can go past it. It matters where a file has one to three big servers on it: with
/// more, all of its holes are promised.
///
/// Another is that a server which starts over goes to the places it went to before. What it filled stays filled,
/// and its successor counts with as much as it did, for which nobody checks the RAM again. To count that one with
/// less would only let others in sooner, while it may still fill as much as any server.
pub fn of_holes<'a>(len: u64, holes: u64, servers: impl IntoIterator<Item = &'a Reservation>) -> u64 {
    let may_fill = |r: &Reservation| match r {
        Reservation::Server { .. } => to_grow(len),
        _ => len,
    };
    holes.min(servers.into_iter().map(may_fill).sum())
}

/// How much of `available` a dump to a disk may take for what waits for that disk, before it is slowed down
/// to it. `None`: as much as it likes. With this little left, that alone fills the rest, and the kernel ends
/// the server that is being saved to get the host out of it.
pub fn dump_may_take(available: u64) -> Option<u64> {
    (available < OVER_FROM).then_some(available / 4)
}

/// Whether the host's memory is short, look by look.
#[derive(Debug, Default)]
pub struct Watch {
    short: bool,
}

/// What a look at the host's memory found out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// Less than [`SHORT_BELOW`] is available.
    Short,
    /// [`OVER_FROM`] is again.
    Over,
}

impl Watch {
    /// `available` bytes now. Each turn is told once.
    pub fn look(&mut self, available: u64) -> Option<Turn> {
        let turn = match self.short {
            false if available < SHORT_BELOW => Turn::Short,
            true if available >= OVER_FROM => Turn::Over,
            _ => return None,
        };
        self.short = turn == Turn::Short;
        Some(turn)
    }

    pub fn is_short(&self) -> bool {
        self.short
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    #[test]
    fn a_server_may_grow_by_a_quarter_of_its_memory_but_not_past_it() {
        assert_eq!(to_grow(2 * GIB), 512 * MIB);
        assert_eq!(to_grow(8 * GIB), 2 * GIB);
        assert_eq!(to_grow(GIB), 256 * MIB);
        assert_eq!(to_grow(512 * MIB), 256 * MIB, "a quarter would be too little");
        assert_eq!(to_grow(200 * MIB), 200 * MIB, "no more than it has");
    }

    #[test]
    fn a_running_server_keeps_its_room_to_grow_until_its_limit_is_near() {
        let of = |used| promised(2 * GIB, 0, used);
        assert_eq!(of(0), 512 * MIB);
        // `MemAvailable` lacks what it uses, so the promise doesn't shrink with it.
        assert_eq!(of(260 * MIB), 512 * MIB);
        assert_eq!(of(1536 * MIB), 512 * MIB);
        assert_eq!(of(1900 * MIB), 148 * MIB, "what is left up to its limit");
        assert_eq!(of(2 * GIB), 0);
        assert_eq!(of(3 * GIB), 0, "Firecracker's own memory comes on top");
    }

    #[test]
    fn what_a_start_loads_is_promised_until_it_is_there() {
        let of = |used| promised(2 * GIB, 830 * MIB, used);
        assert_eq!(of(0), 1342 * MIB);
        assert_eq!(of(400 * MIB), 942 * MIB, "loaded in part: the rest and the room");
        assert_eq!(of(830 * MIB), 512 * MIB);
        assert_eq!(of(1000 * MIB), 512 * MIB);
        // Never more than the whole.
        assert_eq!(promised(2 * GIB, 1800 * MIB, 0), 2 * GIB);
        assert_eq!(promised(2 * GIB, 2 * GIB, 100 * MIB), 1948 * MIB);
    }

    /// Whoever takes over from a server (a reset's successor) needs no more than that one had and was
    /// still promised, whatever it had taken. Once that one answers, all it hasn't loaded isn't promised any
    /// more, and its successor may need as much beyond: never more than that.
    #[test]
    fn a_server_and_its_promise_cover_its_successor_but_for_what_it_never_loaded() {
        for loads in [0, 830 * MIB, 2 * GIB] {
            for used in (0..=2048).step_by(64).map(|m| m * MIB) {
                let needs = promised(2 * GIB, loads, 0);
                let all = used + promised(2 * GIB, loads, used);
                assert!(all >= needs, "{loads} {used}");
                let started = used + promised(2 * GIB, 0, used);
                assert!(started + loads.saturating_sub(used) >= needs, "{loads} {used}");
            }
        }
    }

    #[test]
    fn a_server_in_ordinary_memory_counts_as_the_policy_says_and_the_others_whole() {
        use MemoryBacking::*;
        let of = |room, backing, loads| of_server(room, backing, 2048, loads);
        for backing in [File4k, Uffd4k] {
            let whole = Reservation::Ram {
                bytes: 2 * GIB,
                fc_pid: None,
            };
            assert_eq!(of(RoomPolicy::Full, backing, Loads::Bytes(GIB)), whole);
            for (loads, bytes) in [
                (Loads::Nothing, 0),
                (Loads::Bytes(830 * MIB), 830 * MIB),
                (Loads::Bytes(9 * GIB), 2 * GIB),
                (Loads::Whole, 2 * GIB),
            ] {
                assert_eq!(
                    of(RoomPolicy::Expected, backing, loads),
                    Reservation::Server {
                        bytes: 2 * GIB,
                        loads: bytes,
                        fc_pid: None
                    }
                );
            }
        }
        for room in [RoomPolicy::Full, RoomPolicy::Expected] {
            assert_eq!(
                of(room, Hugetlb2m, Loads::Nothing),
                Reservation::Hugepages {
                    pages: 1024,
                    fc_pid: None
                }
            );
            assert_eq!(
                of(room, Memfd, Loads::Nothing),
                Reservation::Sandbox {
                    bytes: 2 * GIB,
                    pid: None
                }
            );
        }
    }

    #[test]
    fn a_restore_loads_what_it_does_not_map() {
        use MemoryBacking::*;
        for (backing, nonzero, loads) in [
            (File4k, 830 * MIB, Loads::Nothing),
            (Hugetlb2m, 830 * MIB, Loads::Nothing),
            (Uffd4k, 830 * MIB, Loads::Bytes(830 * MIB)),
            (Uffd4k, 0, Loads::Whole),
            (Memfd, 0, Loads::Whole),
        ] {
            assert_eq!(Loads::of_restore(backing, nonzero), loads, "{backing} {nonzero}");
        }
        let d = tempfile::tempdir().unwrap();
        let store = crate::store::Store::new(&d.path().join("home"), &d.path().join("run"));
        let mut m = crate::manifest::tests::sample_in(&store);
        m.artifacts.mem.nonzero_bytes = 830 * MIB;
        // Its memory only in an object store, a daemon that maps its hot files loads it as well.
        let far = (Uffd4k, Loads::Bytes(830 * MIB));
        for mode in [File4k, Hugetlb2m, Uffd4k] {
            assert_eq!(of_restore(mode, false, &m), far, "{mode}");
        }
        assert_eq!(of_restore(File4k, true, &m), (File4k, Loads::Nothing));
        assert_eq!(of_restore(Uffd4k, true, &m), far);
    }

    #[test]
    fn each_server_on_a_hot_file_may_fill_holes_of_its_own() {
        let of = |room, holes, servers| {
            let one = of_server(room, MemoryBacking::File4k, 2048, Loads::Nothing);
            of_holes(2 * GIB, holes, &vec![one; servers])
        };
        use RoomPolicy::*;
        assert_eq!(of(Expected, 932 * MIB, 1), 512 * MIB);
        assert_eq!(of(Expected, 932 * MIB, 2), 932 * MIB, "no more than there are");
        assert_eq!(of(Expected, 1500 * MIB, 2), 1024 * MIB);
        assert_eq!(of(Expected, 100 * MIB, 1), 100 * MIB);
        assert_eq!(of(Full, 932 * MIB, 1), 932 * MIB);
        assert_eq!(of(Full, 932 * MIB, 3), 932 * MIB, "they fill once");
        for room in [Expected, Full] {
            assert_eq!(of(room, 932 * MIB, 0), 0, "nobody is there to fill any");
        }
    }

    #[test]
    fn a_dump_is_only_slowed_down_while_nothing_new_starts() {
        assert_eq!(dump_may_take(100 * MIB), Some(25 * MIB));
        assert_eq!(dump_may_take(OVER_FROM - 4), Some(OVER_FROM / 4 - 1));
        assert_eq!(dump_may_take(OVER_FROM), None);
    }

    #[test]
    fn short_memory_is_told_once_until_it_is_over() {
        let mut w = Watch::default();
        assert_eq!(w.look(GIB), None);
        assert_eq!(w.look(SHORT_BELOW), None);
        assert_eq!(w.look(SHORT_BELOW - 1), Some(Turn::Short));
        assert!(w.is_short());
        // Not over by a few MiB, nor told again.
        for mib in [10, 255, 256, 300, 511] {
            assert_eq!(w.look(mib * MIB), None, "{mib}");
            assert!(w.is_short());
        }
        assert_eq!(w.look(OVER_FROM), Some(Turn::Over));
        assert!(!w.is_short());
        assert_eq!(w.look(300 * MIB), None);
        assert_eq!(w.look(0), Some(Turn::Short));
    }
}
