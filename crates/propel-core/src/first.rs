//! Which parts of its memory a server asks for first when it wakes (`mem.first.json`), so that its next
//! wake loads them before it asks.
//!
//! A wake pages its memory from the snapshot's chunks ([`crate::uffd`]). Until it answers, a server
//! asks for hundreds of them, one after the other, and waits for each. What it asks for hardly changes
//! from one wake to the next, as its memory stays laid out as it is: of 370 chunks, 98 in 100 were the
//! same, and 10 were asked for no more. So the handler keeps the order, the next hibernate writes it
//! beside the memory it makes, and the wake from there has them loaded by several threads at once.
//!
//! **A snapshot that many servers are started from** has none when it is made. Its first server is
//! served without, and once it answers, what it asked for is written beside the snapshot
//! ([`crate::snapshots::keep_first`]) for all others. That happens once: they all start from the same
//! memory. One list serves them wherever that comes from, the hot file, the chunks on the disk or an
//! object store, as all of them are loaded in units of 2 MiB. (Learned from chunks, it lacks those that are
//! all zero: a start from the hot file asks for them itself.) A base of layered builds has one from the first
//! build that restored it ([`crate::build::layered`]).
//!
//! **What isn't needed any more leaves it again.** A chunk that was loaded ahead is never asked for, so
//! it can't be seen whether it was needed. Each wake leaves out one in [`LEAVE_OUT`], another one each
//! time: it comes back if the server asks for it. Not so with a snapshot's list: it isn't learned again, so
//! every start would do without the same ones, for nothing ([`First::for_all`]).
//!
//! **It goes where the snapshot goes** ([`crate::remote`]): a push uploads it, a pull brings it along.
//!
//! It is a hint: a missing, damaged or wrong one costs time or memory, never contents. A cold boot lays
//! the memory out anew and starts without one.

use crate::{PropelError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Beside `vmstate` in a snapshot's directory.
pub const FILE: &str = "mem.first.json";
const FORMAT: &str = "propel.first/v1";
/// One in this many chunks isn't loaded ahead, to see whether it still has to be.
const LEAVE_OUT: u64 = 16;
/// The largest file read: every 2 MiB chunk of a 256 GiB guest.
pub const MAX_BYTES: u64 = 2 << 20;

/// The chunks a server asked for until it answered, in that order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct First {
    format: String,
    page_bytes: u64,
    /// The wakes it was learned from, one after the other; 0 for a list that isn't learned again.
    wakes: u64,
    /// Their indexes in the memory file, in units of `page_bytes`.
    pages: Vec<u64>,
}

impl First {
    /// What a server that never woke before is known to ask for: nothing.
    pub fn unknown(page_bytes: u64) -> First {
        First {
            format: FORMAT.into(),
            page_bytes,
            wakes: 0,
            pages: Vec::new(),
        }
    }

    /// What the wake that began with `self` learned: it was given or asked for `pages`.
    pub fn next(&self, pages: Vec<u64>) -> First {
        First {
            // Whatever a file from elsewhere says.
            wakes: self.wakes.wrapping_add(1),
            pages,
            ..First::unknown(self.page_bytes)
        }
    }

    /// As the list of a snapshot, for all servers started from it: it stays as it is, so none is left out.
    pub fn for_all(self) -> First {
        First { wakes: 0, ..self }
    }

    pub fn page_bytes(&self) -> u64 {
        self.page_bytes
    }

    pub fn is_unknown(&self) -> bool {
        self.pages.is_empty()
    }

    #[cfg(test)]
    pub fn pages(&self) -> &[u64] {
        &self.pages
    }

    /// The chunks to load ahead, in order: all but those left out this time.
    pub fn ahead(&self) -> impl Iterator<Item = u64> + '_ {
        let out = (self.wakes > 0).then_some(self.wakes % LEAVE_OUT);
        self.pages
            .iter()
            .copied()
            .filter(move |p| Some(p % LEAVE_OUT) != out)
    }

    /// The one in snapshot dir `dir`, for memory in chunks of `page_bytes`; one that isn't there or can't
    /// be used is [`First::unknown`].
    pub fn read(dir: &Path, page_bytes: u64) -> First {
        let path = dir.join(FILE);
        let known = || -> std::result::Result<Option<First>, String> {
            match std::fs::metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.to_string()),
                Ok(m) if m.len() > MAX_BYTES => return Err(format!("{} bytes", m.len())),
                Ok(_) => {}
            }
            let raw = std::fs::read(&path).map_err(|e| e.to_string())?;
            let f: First = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            if (f.format.as_str(), f.page_bytes) != (FORMAT, page_bytes) {
                return Err(format!("{:?} of {} bytes", f.format, f.page_bytes));
            }
            Ok(Some(f))
        };
        known()
            .unwrap_or_else(|why| {
                crate::logln!("{}: not used: {why}", path.display());
                None
            })
            .unwrap_or_else(|| First::unknown(page_bytes))
    }

    /// Writes it into snapshot dir `dir` (one being staged: its commit makes it durable).
    pub fn write(&self, dir: &Path) -> Result<()> {
        let path = dir.join(FILE);
        let json = serde_json::to_vec(self).map_err(PropelError::internal)?;
        std::fs::write(&path, json).map_err(|e| PropelError::io("write", &path, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: u64 = 2 << 20;

    #[test]
    fn a_wakes_order_is_read_back_and_anything_else_is_unknown() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(First::read(d.path(), PAGE), First::unknown(PAGE), "none there");
        let f = First::unknown(PAGE).next(vec![19, 0, 1006]);
        f.write(d.path()).unwrap();
        assert_eq!(First::read(d.path(), PAGE), f);
        assert!(!f.is_unknown() && First::unknown(PAGE).is_unknown());
        assert!(First::read(d.path(), 4096).is_unknown(), "other chunks");
        for bad in [
            "",
            "{",
            r#"{"format":"propel.first/v2","page_bytes":2097152,"wakes":1,"pages":[1]}"#,
        ] {
            std::fs::write(d.path().join(FILE), bad).unwrap();
            assert!(First::read(d.path(), PAGE).is_unknown(), "{bad:?}");
        }
        std::fs::write(d.path().join(FILE), vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert!(First::read(d.path(), PAGE).is_unknown(), "too large");
        assert!(f.write(&d.path().join("none")).is_err());
    }

    #[test]
    fn every_chunk_is_left_out_once_in_a_while() {
        let all: Vec<u64> = (0..64).rev().collect();
        let mut f = First::unknown(PAGE);
        let mut left_out = std::collections::BTreeSet::<u64>::new();
        for _ in 0..LEAVE_OUT {
            f = f.next(all.clone());
            let ahead: Vec<u64> = f.ahead().collect();
            assert_eq!(ahead.len(), 60);
            assert!(ahead.is_sorted_by(|a, b| a > b), "in the order it was asked for");
            left_out.extend(all.iter().filter(|p| !ahead.contains(p)));
        }
        assert_eq!(left_out.len(), 64);
        assert!(
            f.clone().for_all().ahead().eq(all.iter().copied()),
            "none of a snapshot's"
        );
        assert_eq!(First::unknown(PAGE).ahead().count(), 0);
        f.wakes = u64::MAX;
        assert_eq!(f.next(all).wakes, 0, "a file may say anything");
    }
}
