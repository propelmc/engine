//! The holes of a hot file that servers map, kept while one of them is dumped.
//!
//! A hole is where the snapshot's memory is zero, and nobody writes to a hot file: a server's changes are
//! copies of its own. But the kernel fills a hole that is only read, and Firecracker reads the server's
//! whole memory for a dump. One checkpoint would so take the RAM of all holes (930 MiB of a 2 GiB server
//! that is mostly heap), for as long as the file is there, and promised to nobody
//! ([`crate::room::of_holes`]). What it fills is zeros, so it is given back right behind the dump.

use super::{ahead, data_extents, seek};
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

/// How often what was filled is given back: a dump fills a few MiB in this time.
const EVERY: Duration = Duration::from_millis(5);

/// The hot file that a server maps, open for its holes.
#[derive(Debug)]
pub struct Mapped(File);

impl Mapped {
    pub fn open(path: &Path) -> io::Result<Mapped> {
        File::options().read(true).write(true).open(path).map(Mapped)
    }

    /// Makes `dump`, which reads a mapping of the file, and keeps the file's holes. That it couldn't
    /// is no reason to fail the dump.
    pub fn keeping_holes<T>(&self, dump: impl FnOnce() -> T) -> T {
        let holes = holes(&self.0);
        let (ended, end) = mpsc::channel::<()>();
        std::thread::scope(|s| {
            s.spawn(|| {
                let end = end;
                while end.recv_timeout(EVERY) == Err(mpsc::RecvTimeoutError::Timeout) {
                    give_back(&self.0, &holes);
                }
                give_back(&self.0, &holes);
            });
            // Dropped once the dump is over, whichever way.
            let _ended = ended;
            dump()
        })
    }
}

/// The ranges of `f` without data.
fn holes(f: &File) -> Vec<(u64, u64)> {
    let len = f.metadata().map_or(0, |m| m.len());
    let mut holes = Vec::new();
    let mut at = 0;
    for (from, to) in data_extents(f, len).into_iter().chain([(len, len)]) {
        if at < from {
            holes.push((at, from));
        }
        at = to;
    }
    holes
}

/// Makes holes again of `holes`. From the first data in one on, whatever is there: finding out how far it
/// goes takes longer.
fn give_back(f: &File, holes: &[(u64, u64)]) {
    for &(from, to) in holes {
        if let Ok(data) = seek(f, from, libc::SEEK_DATA)
            && data < to
        {
            let _ = ahead::keep_hole(f, data..to);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::PAGE;
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, MetadataExt};

    /// A mapping as a server's: what is written stays its own.
    struct Private(*mut u8, usize);

    impl Private {
        fn of(f: &File) -> Private {
            let len = f.metadata().unwrap().len() as usize;
            let prot = libc::PROT_READ | libc::PROT_WRITE;
            // SAFETY: a new private mapping of an open file, of its length.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    prot,
                    libc::MAP_PRIVATE,
                    f.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED);
            Private(p.cast(), len)
        }

        fn bytes(&mut self) -> &mut [u8] {
            // SAFETY: `of` mapped it, and nothing else has this reference.
            unsafe { std::slice::from_raw_parts_mut(self.0, self.1) }
        }
    }

    impl Drop for Private {
        fn drop(&mut self) {
            // SAFETY: exactly what `of` mapped.
            unsafe { libc::munmap(self.0.cast(), self.1) };
        }
    }

    #[test]
    fn a_dump_leaves_the_holes_of_the_file_it_reads() {
        let d = tempfile::tempdir_in("/dev/shm").unwrap();
        let path = d.path().join("a.mem");
        let f = File::create_new(&path).unwrap();
        // Data, a hole, data and a hole up to the end.
        f.set_len(16 * PAGE).unwrap();
        f.write_all_at(&[1; PAGE as usize], 0).unwrap();
        f.write_all_at(&[2; PAGE as usize], 8 * PAGE).unwrap();
        let taken = || f.metadata().unwrap().blocks() * 512;
        assert_eq!(taken(), 2 * PAGE);

        let hot = Mapped::open(&path).unwrap();
        assert_eq!(holes(&hot.0), [(PAGE, 8 * PAGE), (9 * PAGE, 16 * PAGE)]);
        let mut server = Private::of(&hot.0);
        server.bytes()[2 * PAGE as usize] = 7;
        server.bytes()[8 * PAGE as usize] = 8;
        let filled = taken();
        assert!(filled > 2 * PAGE, "a write in a hole fills the file: {filled}");

        // Without it, a dump takes the RAM of all holes.
        let mut dumped = vec![0; server.1];
        dumped.copy_from_slice(server.bytes());
        assert_eq!(taken(), 16 * PAGE);
        let whole = hot.keeping_holes(|| server.bytes().to_vec());
        assert!(whole == dumped, "the dump differs");
        // The holes there were at its start: what had data then is left alone.
        assert_eq!(taken(), 16 * PAGE);

        give_back(&hot.0, &[(PAGE, 8 * PAGE), (9 * PAGE, 16 * PAGE)]);
        assert_eq!(taken(), 2 * PAGE);
        // The dump goes on while they are given back: what it reads stays right, and none is left filled.
        let mut again = vec![0; server.1];
        let most = hot.keeping_holes(|| {
            let mut most = 0;
            for (to, from) in again
                .chunks_mut(PAGE as usize)
                .zip(server.bytes().chunks(PAGE as usize))
            {
                to.copy_from_slice(from);
                std::thread::sleep(2 * EVERY);
                most = most.max(taken());
            }
            most
        });
        assert!(again == dumped, "the dump differs");
        assert_eq!(taken(), 2 * PAGE);
        assert!(most < 10 * PAGE, "only given back at the end: {most}");
        assert_eq!(
            (
                server.bytes()[2 * PAGE as usize],
                server.bytes()[3 * PAGE as usize]
            ),
            (7, 0)
        );
        assert_eq!((server.bytes()[0], server.bytes()[8 * PAGE as usize]), (1, 8));
    }

    #[test]
    fn a_full_file_and_an_empty_one_have_no_holes() {
        let d = tempfile::tempdir_in("/dev/shm").unwrap();
        let path = d.path().join("a.mem");
        std::fs::write(&path, []).unwrap();
        assert!(holes(&File::open(&path).unwrap()).is_empty());
        std::fs::write(&path, [1; 5000]).unwrap();
        assert!(holes(&File::open(&path).unwrap()).is_empty());
        assert_eq!(Mapped::open(&path).unwrap().keeping_holes(|| 3), 3);
        assert_eq!(std::fs::read(&path).unwrap(), [1; 5000]);
        assert!(Mapped::open(&d.path().join("none")).is_err());
    }
}
