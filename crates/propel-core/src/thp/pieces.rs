//! How much of the host's free memory is in pieces of 2 MiB or more (`/proc/buddyinfo`), and what a guest's
//! start and [`super::Pages`] make of that.
//!
//! The kernel gives a huge page at once where such a piece is free. Where none is, it first makes one: it
//! moves the pages of other programs out of the way, tens of thousands for a few huge pages when little is
//! left to gain. While a guest is held at its start that is time well spent. While it runs it isn't: whoever
//! uses one of those pages waits for it, this guest and the servers beside it.

/// Where the kernel says how many free pieces it has, for each zone and size.
const BUDDYINFO: &str = "/proc/buddyinfo";
/// The first of its columns that counts pieces of 2 MiB: 512 pages of 4 KiB, 2 to the power of this.
const ORDER: usize = 9;

/// How many blocks of 2 MiB the host's free pieces hold; `None`: the kernel doesn't say.
pub(super) fn free() -> Option<u64> {
    blocks(&std::fs::read_to_string(BUDDYINFO).ok()?)
}

/// `Node 0, zone   Normal   2114   1070 …`: the pieces of 1 page, of 2, of 4, and so on.
fn blocks(buddyinfo: &str) -> Option<u64> {
    let mut found = None;
    for l in buddyinfo.lines() {
        let Some((_, zone)) = l.split_once("zone") else {
            continue;
        };
        let pieces = zone.split_whitespace().skip(1 + ORDER).zip(0u32..);
        let blocks: u64 = pieces
            .filter_map(|(n, more)| Some(n.parse::<u64>().ok()? << more))
            .sum();
        *found.get_or_insert(0) += blocks;
    }
    found
}

/// Whether there is a huge page to be had for nothing, as far as the last miss tells: the kernel keeps some
/// free pieces back, so a miss says that as many as were free then are of no use.
#[derive(Debug, Default)]
pub(super) struct Room {
    kept: u64,
}

impl Room {
    /// None to be had while no more than `free` are.
    pub(super) fn none_of(free: Option<u64>) -> Room {
        Room {
            kept: free.unwrap_or_default(),
        }
    }

    /// Whether it is worth asking, with `free` blocks free now. Always, where the kernel doesn't say.
    pub(super) fn worth_asking(&mut self, free: Option<u64>) -> bool {
        let Some(free) = free else {
            return true;
        };
        let more = free > self.kept;
        self.kept = self.kept.min(free);
        more
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "\
Node 0, zone      DMA      0      0      0      0      0      0      0      0      0      1      3
Node 0, zone    DMA32   1027    660    411    262    140     76     32     15      9      5    220
Node 0, zone   Normal  80242  41075  13056   2920    554    100     21      8      0      0      0
";

    #[test]
    fn free_pieces_count_in_blocks_of_2_mib() {
        assert_eq!(blocks(HOST), Some((1 + 3 * 2) + (5 + 220 * 2)));
        // A kernel that knows larger pieces.
        let larger = "Node 1, zone   Normal 9 9 9 9 9 9 9 9 9 1 1 1 1\n";
        assert_eq!(blocks(larger), Some(1 + 2 + 4 + 8));
        assert_eq!(blocks(""), None);
        assert_eq!(free().is_some(), std::path::Path::new(BUDDYINFO).exists());
    }

    #[test]
    fn a_miss_says_how_many_free_pieces_are_of_no_use() {
        let mut r = Room::default();
        assert!(!r.worth_asking(Some(0)) && r.worth_asking(Some(1)));
        r = Room::none_of(Some(40));
        assert!(!r.worth_asking(Some(40)) && r.worth_asking(Some(41)));
        // What was given away since comes back: that is room.
        assert!(!r.worth_asking(Some(10)) && r.worth_asking(Some(12)));
        // Nobody says how many are free.
        assert!(r.worth_asking(None) && Room::none_of(None).worth_asking(None));
    }
}
