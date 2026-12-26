//! Whether a volume has all that its server wrote ([`Disk`]).
//!
//! A server's word that its world is saved isn't enough: Paper says `Saved the game` on a full disk too, after it
//! lost what didn't fit. And it doesn't write that again: a scoreboard counts as saved before it is written. So a
//! loss counts for as long as the VM runs, whether a save was going on or not ([`Disk::lost`]):
//!
//! - an error in the server's log that a write failed ([`flush::failed_write`]), if it may have been one to the volume
//!   ([`Disk::logged`]): the same words may be about another disk, as a full `/tmp`;
//! - a volume with no [`ROOM`] at any look while a save went on ([`Disk::look`]). Where a write found none, some of
//!   the world is missing, and only the server knows of which;
//! - something that the kernel couldn't write back ([`Disk::sync`]). It tells that once, and then takes what it lost
//!   for written.
//!
//! One that is full before anybody asks for a save has lost nothing yet: that is no loss, only a reason not to ask
//! ([`Disk::refusal`]).

use crate::flush::{self, Why};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// With less room than this a volume is full: a chunk takes up to that much.
pub const ROOM: u64 = 1 << 20;
/// With less than this, a write that failed for want of room may have been to this volume: a file can be bigger than
/// a chunk, and what didn't fit may be deleted by the time the server logs it.
const SHORT: u64 = 16 << 20;
/// How to make room on a volume.
const HOW: &str = "`propel-engine exec NAME --shell -- COMMAND` runs a command in the server's machine";
/// How much of a server's line is shown.
const SHOWN: usize = 200;

/// What a filesystem has left for a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Left {
    pub bytes: u64,
    /// `None` where the filesystem has no limit of them.
    pub files: Option<u64>,
    /// As Linux makes one whose disk failed.
    pub is_read_only: bool,
}

impl Left {
    /// Of the filesystem that holds `dir`.
    pub fn of(dir: &Path) -> io::Result<Left> {
        statvfs(dir).map(Left::from)
    }

    /// Why nothing can be saved to it: `full (…)`, `read-only`.
    fn problem(self) -> Option<String> {
        match self {
            Left {
                is_read_only: true, ..
            } => Some("read-only, as its disk failed".into()),
            Left { bytes, .. } if bytes < ROOM => Some(format!("full ({} KiB free)", bytes >> 10)),
            Left { files: Some(0), .. } => Some("full (no room for another file)".into()),
            _ => None,
        }
    }

    fn is_full(self) -> bool {
        !self.is_read_only && self.problem().is_some()
    }

    /// Whether a write to it may have failed as `why` says.
    fn explains(self, why: Why) -> bool {
        match why {
            Why::NoRoom => self.bytes < SHORT || self.files.is_some_and(|n| n < 16),
            Why::ReadOnly => self.is_read_only,
            Why::Other => true,
        }
    }
}

impl From<libc::statvfs> for Left {
    #[allow(clippy::unnecessary_cast, reason = "u32 or u64, by the platform")]
    fn from(s: libc::statvfs) -> Left {
        Left {
            // Without what is kept for root.
            bytes: s.f_bavail as u64 * s.f_frsize as u64,
            files: (s.f_files > 0).then_some(s.f_favail as u64),
            is_read_only: s.f_flag & libc::ST_RDONLY != 0,
        }
    }
}

pub fn statvfs(dir: &Path) -> io::Result<libc::statvfs> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
    // SAFETY: a zeroed statvfs is a valid out-buffer, and `path` a C string.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        crate::cvt(libc::statvfs(path.as_ptr(), &mut s))?;
        Ok(s)
    }
}

/// Writes the filesystem holding `f` back to its disk: `syncfs(2)`, which (unlike `sync(2)`)
/// reports a writeback error — the volume's disk failing, its host out of space — so a flush
/// never claims a save the disk did not take.
fn sync_fs(f: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `f` is an open descriptor for the call's duration.
        if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "linux"))]
    crate::fsync(f)?;
    Ok(())
}

#[derive(Debug)]
struct Lost {
    at: Instant,
    why: String,
}

/// A volume's disk, for as long as its VM runs.
#[derive(Debug)]
pub struct Disk {
    /// The server's directory, on the volume.
    pub dir: PathBuf,
    pub left: fn(&Path) -> io::Result<Left>,
    pub sync: fn(&File) -> io::Result<()>,
    /// The first thing that the server wrote and the volume may not have.
    lost: Mutex<Option<Lost>>,
}

impl Disk {
    pub fn of(dir: PathBuf) -> Disk {
        Disk {
            dir,
            left: Left::of,
            sync: sync_fs,
            lost: Mutex::default(),
        }
    }

    /// While a save goes on: if nothing can be saved to it right now, some of the world is [`Disk::lost`]. (One that
    /// can't be looked at isn't full.)
    pub fn look(&self) {
        if let Some(problem) = (self.left)(&self.dir).ok().and_then(Left::problem) {
            self.lose(format!("it was {problem}"));
        }
    }

    /// Why the server isn't to be asked for a save.
    pub fn refusal(&self) -> Option<String> {
        self.lost().or_else(|| {
            let left = (self.left)(&self.dir).ok()?;
            let problem = left.problem()?;
            Some(match left.is_full() {
                true => format!("the volume is {problem}. Make room on it and try again ({HOW})"),
                false => format!("the volume is {problem}"),
            })
        })
    }

    /// Whether `failed` was a write to the volume, by all that can be seen.
    fn is_ours(&self, failed: &flush::FailedWrite) -> bool {
        if failed.file.as_ref().is_some_and(|f| !f.starts_with(&self.dir)) {
            return false;
        }
        let Ok(left) = (self.left)(&self.dir) else {
            return true;
        };
        // Of the two, the full one is meant.
        let is_tmps = failed.why == Why::NoRoom
            && failed.file.is_none()
            && !left.is_full()
            && (self.left)(Path::new("/tmp")).is_ok_and(Left::is_full);
        left.explains(failed.why) && !is_tmps
    }

    /// The server logged `line`.
    pub fn logged(&self, line: &str) {
        let Some(failed) = flush::failed_write(line) else {
            return;
        };
        if !self.is_ours(&failed) {
            return;
        }
        let shown: String = flush::plain(line).chars().take(SHOWN).collect();
        let free = (self.left)(&self.dir).map_or_else(
            |_| String::new(),
            |l| format!(", with {} KiB free on it", l.bytes >> 10),
        );
        self.lose(format!("the server logged {shown:?}{free}"));
    }

    /// Some of what the server wrote may be missing from now on. The first reason stays: it says since when.
    pub fn lose(&self, why: String) {
        let mut lost = self.lost.lock().unwrap_or_else(|e| e.into_inner());
        lost.get_or_insert_with(|| Lost {
            at: Instant::now(),
            why,
        });
    }

    /// What may be missing on the volume, since when, and what to do: no save makes up for it.
    pub fn lost(&self) -> Option<String> {
        let lost = self.lost.lock().unwrap_or_else(|e| e.into_inner());
        let Lost { at, why } = lost.as_ref()?;
        let now = match (self.left)(&self.dir) {
            Ok(left) if left.is_full() => {
                format!(". Make room on it, or the next start can't save its world either ({HOW})")
            }
            _ => String::new(),
        };
        Some(format!(
            "some of the world may be missing on the volume, as {} ago {why}. A server doesn't write that again, so \
             trying again doesn't help{now}",
            span(at.elapsed())
        ))
    }

    /// Writes the volume back. `Err` if it couldn't even be asked for; what it didn't take is [`Disk::lost`].
    pub fn sync(&self) -> Result<(), String> {
        let f = File::open(&self.dir).map_err(|e| format!("the volume can't be written back: {e}"))?;
        if let Err(e) = (self.sync)(&f) {
            let _ = writeln!(
                io::stderr(),
                "propel-guest-init: syncfs {}: {e}",
                self.dir.display()
            );
            self.lose("the volume's disk didn't take what was written to it".into());
        }
        Ok(())
    }
}

/// `40 s`, `12 min`, `3 h`.
pub fn span(d: Duration) -> String {
    match d.as_secs() {
        s @ ..120 => format!("{s} s"),
        s @ ..7200 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    const LEFT: Left = Left {
        bytes: 1 << 30,
        files: Some(1000),
        is_read_only: false,
    };
    const NO_ROOM: &str = "java.io.IOException: No space left on device";

    fn disk(left: fn(&Path) -> io::Result<Left>) -> Disk {
        Disk {
            left,
            ..Disk::of("/srv/server".into())
        }
    }

    #[test]
    fn a_volume_is_full_without_room_for_a_chunk_or_for_a_file() {
        let left = |bytes, files| Left { bytes, files, ..LEFT }.problem();
        assert_eq!(left(ROOM, Some(1)), None);
        assert_eq!(left(ROOM, None), None, "one that doesn't count its files");
        assert_eq!(left(ROOM - 1, Some(1)).unwrap(), "full (1023 KiB free)");
        assert!(left(ROOM, Some(0)).unwrap().contains("another file"));
        let read_only = Left {
            is_read_only: true,
            ..LEFT
        };
        assert!(read_only.problem().unwrap().starts_with("read-only"));
    }

    #[test]
    fn a_real_directory_has_room_and_a_missing_one_says_nothing() {
        let d = tempfile::tempdir().unwrap();
        let mut disk = Disk::of(d.path().into());
        let mut s = statvfs(d.path()).unwrap();
        assert!(Left::from(s).bytes > 0 && !Left::from(s).is_read_only);
        // What is kept for root is no room, and a filesystem with no count of files has no end of them.
        (s.f_frsize, s.f_bfree, s.f_bavail) = (4096, 500, 3);
        (s.f_files, s.f_ffree, s.f_favail) = (100, 50, 7);
        assert_eq!((Left::from(s).bytes, Left::from(s).files), (3 * 4096, Some(7)));
        s.f_files = 0;
        s.f_flag |= libc::ST_RDONLY;
        assert_eq!((Left::from(s).files, Left::from(s).is_read_only), (None, true));
        assert!(statvfs(Path::new("a\0b")).is_err());
        disk.sync().unwrap();
        // That it can't be opened is no write that failed.
        disk.dir = d.path().join("missing");
        disk.look();
        assert!(disk.sync().unwrap_err().contains("can't be written back"));
        assert_eq!(disk.lost(), None);
    }

    #[test]
    fn what_the_kernel_lost_once_is_lost_for_good() {
        static CALLS: AtomicU32 = AtomicU32::new(0);
        let disk = Disk {
            dir: "/".into(),
            // As the kernel does: it says so once.
            sync: |_| match CALLS.fetch_add(1, Ordering::SeqCst) {
                1 => Err(io::Error::from_raw_os_error(libc::EIO)),
                _ => Ok(()),
            },
            ..disk(|_| Ok(LEFT))
        };
        disk.sync().unwrap();
        assert_eq!(disk.lost(), None);
        for _ in 0..3 {
            disk.sync().unwrap();
            let why = disk.lost().unwrap();
            assert!(why.contains("0 s ago the volume's disk didn't take"), "{why}");
            assert!(why.contains("trying again doesn't help"), "{why}");
        }
    }

    #[test]
    fn a_write_that_failed_counts_for_good_if_the_volume_looks_like_it() {
        static FREE: AtomicU64 = AtomicU64::new(0);
        let disk = disk(|_| {
            Ok(Left {
                bytes: FREE.load(Ordering::SeqCst),
                ..LEFT
            })
        });
        // Something else is full, as /tmp.
        FREE.store(SHORT, Ordering::SeqCst);
        disk.logged(NO_ROOM);
        disk.logged("java.nio.file.FileSystemException: ./x: Read-only file system");
        FREE.store(300 << 10, Ordering::SeqCst);
        disk.logged("java.nio.file.FileSystemException: /tmp/x: No space left on device");
        disk.logged("java.nio.file.FileSystemException: /srv/server2/x: Input/output error");
        disk.logged("[12:00:00 INFO]: <Bob> No space left on device");
        disk.logged("[12:00:00 ERROR]: Failed to save");
        assert_eq!(disk.lost(), None);
        disk.logged(&format!("{NO_ROOM}{}", "x".repeat(1000)));
        assert!(disk.lost().unwrap().contains("Make room on it"));
        // A later loss doesn't hide since when.
        disk.logged("java.io.IOException: Input/output error");
        FREE.store(1 << 30, Ordering::SeqCst);
        let why = disk.lost().unwrap();
        let says = format!("0 s ago the server logged \"{NO_ROOM}x");
        assert!(why.contains(&says) && why.contains("300 KiB free"), "{why}");
        assert!(why.ends_with("trying again doesn't help"), "{why}");
        assert!(why.len() < 500 && !why.contains("Input/output"), "{why}");
    }

    #[test]
    fn of_a_full_tmp_and_a_volume_with_little_room_the_full_one_is_meant() {
        static FREE: AtomicU64 = AtomicU64::new(ROOM);
        let disk = disk(|dir| {
            let bytes = if dir == Path::new("/tmp") {
                0
            } else {
                FREE.load(Ordering::SeqCst)
            };
            Ok(Left { bytes, ..LEFT })
        });
        disk.logged(NO_ROOM);
        assert_eq!(disk.lost(), None);
        // The server says of what.
        disk.logged("java.nio.file.FileSystemException: /srv/server/x: No space left on device");
        assert!(disk.lost().is_some());
        let disk = Disk {
            lost: Mutex::default(),
            ..disk
        };
        FREE.store(ROOM - 1, Ordering::SeqCst);
        disk.logged(NO_ROOM);
        assert!(disk.lost().is_some());
    }

    #[test]
    fn a_volume_that_is_full_before_a_save_has_lost_nothing_yet() {
        static FREE: AtomicU64 = AtomicU64::new(0);
        let disk = disk(|_| {
            Ok(Left {
                bytes: FREE.load(Ordering::SeqCst),
                ..LEFT
            })
        });
        let why = disk.refusal().unwrap();
        let says = "the volume is full (0 KiB free). Make room on it and try again (`propel-engine exec";
        assert!(why.starts_with(says), "{why}");
        FREE.store(ROOM, Ordering::SeqCst);
        assert_eq!((disk.refusal(), disk.lost()), (None, None));
        disk.lose("it broke".into());
        assert_eq!(disk.refusal(), disk.lost());
        let read_only = super::Disk {
            left: |_| {
                Ok(Left {
                    is_read_only: true,
                    ..LEFT
                })
            },
            ..Disk::of("/".into())
        };
        let why = read_only.refusal().unwrap();
        assert_eq!(why, "the volume is read-only, as its disk failed");
    }

    #[test]
    fn one_that_was_full_as_it_was_saved_may_lack_something() {
        static FREE: AtomicU64 = AtomicU64::new(ROOM);
        let disk = disk(|_| {
            Ok(Left {
                bytes: FREE.load(Ordering::SeqCst),
                ..LEFT
            })
        });
        disk.look();
        assert_eq!(disk.lost(), None);
        FREE.store(0, Ordering::SeqCst);
        disk.look();
        FREE.store(ROOM, Ordering::SeqCst);
        let why = disk.lost().unwrap();
        assert!(why.contains("0 s ago it was full (0 KiB free)"), "{why}");
    }

    #[test]
    fn a_failing_disk_and_one_that_cannot_be_looked_at_count_whatever_room_there_is() {
        const READ_ONLY: &str = "java.io.IOException: Read-only file system";
        let read_only = |_: &Path| {
            Ok(Left {
                is_read_only: true,
                ..LEFT
            })
        };
        let unknown = |_: &Path| Err(io::Error::other("no"));
        let few_files = |_: &Path| {
            Ok(Left {
                files: Some(1),
                ..LEFT
            })
        };
        for (left, line) in [
            (
                (|_| Ok(LEFT)) as fn(&Path) -> io::Result<Left>,
                "java.io.IOException: Input/output error",
            ),
            (read_only, READ_ONLY),
            (unknown, READ_ONLY),
            (unknown, NO_ROOM),
            (few_files, NO_ROOM),
        ] {
            let disk = disk(left);
            disk.logged(line);
            assert!(disk.lost().unwrap().contains(line), "{line}");
        }
    }

    #[test]
    fn a_span_has_one_unit() {
        let of = |s| span(Duration::from_secs(s));
        assert_eq!(
            [of(0), of(119), of(120), of(7199), of(7200)],
            ["0 s", "119 s", "2 min", "119 min", "2 h"]
        );
    }
}
