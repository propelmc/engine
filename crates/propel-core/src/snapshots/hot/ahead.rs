//! A file's room, taken before it is written: as each system does it.

pub use os::{SIZED, TAKES, keep_hole, room_wanted, take_range, take_room};

#[cfg(target_os = "linux")]
mod os {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    /// Whether [`take_room`] can take any here (a file system may still not).
    pub const TAKES: bool = true;
    /// Whether a memory dump's file has its length before the VM writes it: Firecracker overwrites
    /// a file of the right size in place, and makes another anew.
    pub const SIZED: bool = true;

    /// Takes `len` bytes of the file system for the new file `f`, which has that length then.
    /// `false`: it can't ahead.
    pub fn take_room(f: &File, len: u64) -> io::Result<bool> {
        if len == 0 {
            return Ok(false);
        }
        // A tmpfs with `huge=within_size` gives 2 MiB pages only to what is within the file already.
        f.set_len(len)?;
        match take_range(f, 0..len) {
            Ok(()) => Ok(true),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOSYS)) => {
                f.set_len(0)?;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn fallocate(f: &File, mode: libc::c_int, range: std::ops::Range<u64>) -> io::Result<()> {
        let off = |n| libc::off_t::try_from(n).map_err(|_| io::ErrorKind::InvalidInput);
        let (from, len) = (off(range.start)?, off(range.end - range.start)?);
        // SAFETY: fallocate on an open descriptor; it changes that file and no memory of this process.
        match unsafe { libc::fallocate(f.as_raw_fd(), mode, from, len) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Takes what `range` of `f` still lacks.
    pub fn take_range(f: &File, range: std::ops::Range<u64>) -> io::Result<()> {
        fallocate(f, 0, range)
    }

    /// How much has to be free for a file to be given `len` bytes ahead.
    pub fn room_wanted(len: u64) -> u64 {
        len
    }

    /// Gives back what `range` of `f` takes, which reads as zeros from then on. A file system that can't
    /// keeps it.
    pub fn keep_hole(f: &File, range: std::ops::Range<u64>) -> io::Result<()> {
        match fallocate(f, libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, range) {
            Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => Ok(()),
            r => r,
        }
    }
}

/// The VM host's own ([`propel_vmhost`]), which writes the dumps.
#[cfg(target_os = "macos")]
mod os {
    pub use propel_vmhost::{keep_hole, room_wanted, take_room};

    pub const TAKES: bool = true;
    /// The VM host sizes it, and writes into no other, so that it never overwrites a memory that
    /// clones run on.
    pub const SIZED: bool = false;

    /// Nothing is in 2 MiB pages here, so there is no such range.
    pub fn take_range(_: &std::fs::File, _: std::ops::Range<u64>) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs no VMs: files are made, and none ahead.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod os {
    use std::fs::File;
    use std::io;

    pub const TAKES: bool = false;
    pub const SIZED: bool = true;

    pub fn take_room(_: &File, _: u64) -> io::Result<bool> {
        Ok(false)
    }

    pub fn room_wanted(len: u64) -> u64 {
        len
    }

    pub fn take_range(_: &File, _: std::ops::Range<u64>) -> io::Result<()> {
        Ok(())
    }

    pub fn keep_hole(_: &File, _: std::ops::Range<u64>) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn a_new_file_gets_its_room_and_one_that_cant_be_written_none() {
        const LEN: u64 = 1 << 20;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("mem");
        let f = File::create_new(&p).unwrap();
        assert!(!take_room(&f, 0).unwrap());
        // `false` on a file system that takes none ahead.
        let taken = take_room(&f, LEN).unwrap();
        let sized = taken && cfg!(target_os = "linux");
        assert_eq!(f.metadata().unwrap().len(), if sized { LEN } else { 0 });
        assert!(room_wanted(LEN) >= LEN);
        f.set_len(LEN).unwrap();
        keep_hole(&f, 0..LEN).unwrap();
        assert_eq!(f.metadata().unwrap().len(), LEN);
        if taken {
            if cfg!(target_os = "linux") {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(f.metadata().unwrap().blocks(), 0, "it is given back");
            }
            assert!(take_room(&File::open(&p).unwrap(), LEN).is_err());
        }
    }
}
