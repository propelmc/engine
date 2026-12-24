//! How much of a tmpfs hot file is in 2 MiB pages, and asking the kernel for the rest.
//!
//! **Why.** Under `file-4k` servers map the file itself. One that is in 2 MiB pages is mapped 2 MiB at a
//! time, by one entry in each server's page tables; one in 4 KiB pages takes a fault and an entry for
//! each of them. Servers run right on either, only not equally fast.
//!
//! **Why ask again.** The mount asks for huge pages ([`super::SHM_MAPPED`]), but a write takes one only
//! if the kernel has 2 MiB free in one piece at that moment. `MADV_COLLAPSE` has it make room: it moves
//! other pages out of the way, then copies the block over. It works on a file that others map, and on a
//! mapping that is only read. Linux does it for tmpfs since 6.1; an older one says no to every block, and
//! after the first few that is the end of it.
//!
//! **Before it is written, if there is time** ([`prepare`]): a checkpoint's file is allocated while players
//! are still on, and asked for then, so that the pause has nothing left to wait for.
//!
//! **Looking costs next to nothing** ([`Window::is_huge`]): one read in each block that holds data. The
//! kernel maps a huge page whole then, and of small ones only a few around the read, so whether the far
//! end of the block is mapped too tells them apart. `/proc/self/pagemap` says that without any rights.
//! A hole is never read: that would fill it.

use super::PAGE;
use std::fmt;
#[cfg(any(target_os = "linux", test))]
use std::{
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use {super::data_extents, std::fs::File};

/// The most that asking takes for a file of `len` bytes, since somebody waits for it: half a second up to
/// 2 GiB, and as much more as it is longer.
#[cfg(any(target_os = "linux", test))]
fn ask_for(len: u64) -> Duration {
    Duration::from_millis((len >> 22).max(500))
}
/// Whether a block can't be a huge page says nothing of the others (one with a hole can't on a full tmpfs),
/// but this many at the start do.
#[cfg(any(target_os = "linux", test))]
const NEVER: usize = 4;
/// It ends once no block became a huge page for this long. On a host whose free memory is in small
/// pieces the first attempts all miss, and still move enough for later ones to hit.
#[cfg(target_os = "linux")]
const STUCK: Duration = Duration::from_millis(100);

/// Of a hot file's 2 MiB blocks that hold data, how many are one 2 MiB page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Share {
    pub huge: u64,
    pub blocks: u64,
}

impl Share {
    pub fn is_whole(self) -> bool {
        self.huge == self.blocks
    }
}

impl std::ops::Add for Share {
    type Output = Share;
    fn add(self, o: Share) -> Share {
        Share {
            huge: self.huge + o.huge,
            blocks: self.blocks + o.blocks,
        }
    }
}

/// `1108 of 1110 MiB in 2 MiB pages`.
impl fmt::Display for Share {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mib = |blocks| blocks * (PAGE >> 20);
        write!(f, "{} of {} MiB in 2 MiB pages", mib(self.huge), mib(self.blocks))
    }
}

/// What [`settle`] found and did.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settled {
    /// As the file was written.
    pub before: Share,
    /// Once the kernel was asked for the rest.
    pub after: Share,
    pub took: Duration,
}

/// Where the data of each whole 2 MiB block in `extents` ([`data_extents`]) starts, for a file of `len`
/// bytes. A block cut short by the file's end can't be one page, so it doesn't count.
#[cfg(any(target_os = "linux", test))]
fn first_data(extents: &[(u64, u64)], len: u64) -> Vec<u64> {
    let whole = len / PAGE;
    let mut first: Vec<u64> = Vec::new();
    for &(a, b) in extents {
        for block in a / PAGE..b.div_ceil(PAGE).min(whole) {
            if first.last().is_none_or(|&at| at / PAGE < block) {
                first.push(a.max(block * PAGE));
            }
        }
    }
    first
}

/// Has each block of `left` tried by `one` until it is a huge page (`Ok(true)`), the misses again and
/// again: until none are left, none hit for `stuck`, or `max` is over. An error means that it never
/// will be, and once the first [`NEVER`] say so, that none will. How many became one.
#[cfg(any(target_os = "linux", test))]
fn ask(left: Vec<u64>, one: &mut dyn FnMut(u64) -> io::Result<bool>, stuck: Duration, max: Duration) -> u64 {
    let began = Instant::now();
    let (mut left, mut hits, mut hit) = (VecDeque::from(left), 0, began);
    let (mut asked, mut never) = (0, 0);
    while let Some(block) = left.pop_front()
        && began.elapsed() < max
        && hit.elapsed() < stuck
    {
        match one(block) {
            Ok(true) => (hits, hit) = (hits + 1, Instant::now()),
            Ok(false) => left.push_back(block),
            Err(_) => never += 1,
        }
        asked += 1;
        if asked == NEVER && never == NEVER {
            break;
        }
    }
    hits
}

/// How much of `f`, a file on tmpfs, is in 2 MiB pages. Changes nothing.
#[cfg(target_os = "linux")]
pub fn measure(f: &File) -> io::Result<Share> {
    let len = f.metadata()?.len();
    let first = first_data(&data_extents(f, len), len);
    let small = small(&Window::open(f, len)?, &first)?.len() as u64;
    Ok(Share {
        huge: first.len() as u64 - small,
        blocks: first.len() as u64,
    })
}

/// [`measure`]s `f`, and asks the kernel for what isn't in 2 MiB pages: a few milliseconds when all of it
/// is, [`ask_for`] its length at most.
///
/// A file that stays mostly small is used all the same. Whoever would rather fall back to another
/// backing for it has to do so where this returns: nothing maps the file yet.
#[cfg(target_os = "linux")]
pub fn settle(f: &File) -> io::Result<Settled> {
    let began = Instant::now();
    let len = f.metadata()?.len();
    let first = first_data(&data_extents(f, len), len);
    let window = Window::open(f, len)?;
    let small = small(&window, &first)?;
    let blocks = first.len() as u64;
    let huge = blocks - small.len() as u64;
    let gained = ask(small, &mut |at| window.collapse(at), STUCK, ask_for(len));
    Ok(Settled {
        before: Share { huge, blocks },
        after: Share {
            huge: huge + gained,
            blocks,
        },
        took: began.elapsed(),
    })
}

/// Asks the kernel to put all of `f` into 2 MiB pages, a file on tmpfs that is allocated but not written
/// yet: what is written then finds them. Looks at nothing: there is no data to look at, and a block that is
/// one already takes no time. [`ask_for`] its length at most.
#[cfg(target_os = "linux")]
pub fn prepare(f: &File) -> io::Result<()> {
    let len = f.metadata()?.len();
    let window = Window::open(f, len)?;
    let blocks = (0..len / PAGE).map(|b| b * PAGE).collect();
    ask(blocks, &mut |at| window.collapse(at), STUCK, ask_for(len));
    Ok(())
}

/// Of the blocks whose data starts at `first`, those in small pages.
#[cfg(target_os = "linux")]
fn small(window: &Window, first: &[u64]) -> io::Result<Vec<u64>> {
    let mut small = Vec::new();
    for &at in first {
        if !window.is_huge(at)? {
            small.push(at);
        }
    }
    Ok(small)
}

/// A file mapped to look at its pages: read only, shared, and on a 2 MiB boundary, without which the
/// kernel maps no huge page as one.
#[cfg(target_os = "linux")]
struct Window {
    /// All of the address space it took.
    taken: *mut libc::c_void,
    len: usize,
    /// Where the file begins in it.
    base: *mut u8,
    pagemap: File,
}

#[cfg(target_os = "linux")]
impl Window {
    fn open(f: &File, len: u64) -> io::Result<Window> {
        use std::os::fd::AsRawFd;
        let pagemap = File::open("/proc/self/pagemap")?;
        // Up to a boundary, and all of the last block: beyond the file's end nothing is read.
        let file = (len.next_multiple_of(PAGE).max(PAGE)) as usize;
        let len = file + PAGE as usize;
        let map = |at, len, prot, flags, fd| {
            // SAFETY: a new mapping, or one over address space taken for it just before.
            match unsafe { libc::mmap(at, len, prot, flags, fd, 0) } {
                libc::MAP_FAILED => Err(io::Error::last_os_error()),
                p => Ok(p),
            }
        };
        let alone = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let taken = map(std::ptr::null_mut(), len, libc::PROT_NONE, alone, -1)?;
        let skip = (taken as usize).next_multiple_of(PAGE as usize) - taken as usize;
        let base = taken.cast::<u8>().wrapping_add(skip);
        let window = Window {
            taken,
            len,
            base,
            pagemap,
        };
        let over = libc::MAP_SHARED | libc::MAP_FIXED;
        map(base.cast(), file, libc::PROT_READ, over, f.as_raw_fd())?;
        Ok(window)
    }

    /// Whether the block around `at`, an offset in the file that holds data, is one 2 MiB page (see the
    /// module's doc).
    fn is_huge(&self, at: u64) -> io::Result<bool> {
        const SMALL: u64 = super::PAGEMAP_PAGE;
        // SAFETY: inside the mapping, and there is data at `at`, so the read finds a page.
        unsafe { std::ptr::read_volatile(self.base.wrapping_add(at as usize)) };
        let block = at / PAGE * PAGE;
        let far = if at - block < PAGE / 2 {
            block + PAGE - SMALL
        } else {
            block
        };
        let mut entry = [0u8; 8];
        let page = (self.base as u64 + far) / SMALL;
        crate::fsx::read_exact_at(&self.pagemap, &mut entry, page * 8)?;
        Ok(u64::from_ne_bytes(entry) & super::PM_PRESENT != 0)
    }

    /// Asks for the block around `at` as one 2 MiB page. `false`: there is none free, or something uses a
    /// page of the block just now. An error: it never will be one.
    fn collapse(&self, at: u64) -> io::Result<bool> {
        let block = self.base.wrapping_add((at / PAGE * PAGE) as usize);
        // SAFETY: a block of our own mapping, whose contents stay as they are.
        if unsafe { libc::madvise(block.cast(), PAGE as usize, crate::uffd::MADV_COLLAPSE) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINVAL) => Err(e),
            _ => Ok(false),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the address space `open` took, and what it mapped in it.
        unsafe { libc::munmap(self.taken, self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOON: Duration = Duration::from_secs(60);

    #[test]
    fn a_share_adds_up_and_reads_well() {
        let a = Share { huge: 3, blocks: 5 };
        assert!(!a.is_whole() && Share::default().is_whole());
        let all = a + Share { huge: 2, blocks: 2 };
        assert_eq!(all.to_string(), "10 of 14 MiB in 2 MiB pages");
    }

    #[test]
    fn each_whole_block_with_data_counts_once() {
        let at = |extents: &[(u64, u64)], len| first_data(extents, len);
        assert!(at(&[], 4 * PAGE).is_empty());
        // Two pieces in one block, one across a boundary, and a block without any.
        assert_eq!(
            at(
                &[(8192, 12288), (40960, 45056), (2 * PAGE - 4096, 2 * PAGE + 4096)],
                4 * PAGE
            ),
            [8192, 2 * PAGE - 4096, 2 * PAGE]
        );
        // A block that the file's end cuts short can't be one page.
        assert_eq!(at(&[(0, 2 * PAGE + 4096)], 2 * PAGE + 4096), [0, PAGE]);
    }

    #[test]
    fn misses_are_asked_for_again_until_nothing_more_comes() {
        // The second block says no twice.
        let mut asked = Vec::new();
        let n = ask(
            vec![0, 1, 2],
            &mut |b| {
                asked.push(b);
                Ok(b != 1 || asked.iter().filter(|&&a| a == 1).count() == 3)
            },
            SOON,
            SOON,
        );
        assert_eq!((n, asked), (3, vec![0, 1, 2, 1, 1]));
        // None ever does: it ends by itself.
        let t = Instant::now();
        let no = &mut |_| Ok(false);
        assert_eq!(ask(vec![0, 1], no, Duration::from_millis(5), SOON), 0);
        assert_eq!(ask(vec![0, 1], no, SOON, Duration::from_millis(5)), 0);
        assert!(t.elapsed() < SOON);
        // A block that can't be one is left out.
        let but_the_first = &mut |b| match b {
            0 => Err(io::ErrorKind::InvalidInput.into()),
            _ => Ok(true),
        };
        assert_eq!(ask((0..9).collect(), but_the_first, SOON, SOON), 8);
        // A kernel that makes none is asked a few times.
        let mut n = 0;
        let never = &mut |_| {
            n += 1;
            Err(io::ErrorKind::InvalidInput.into())
        };
        assert_eq!(ask((0..100).collect(), never, SOON, SOON), 0);
        assert_eq!(n, NEVER);
    }

    #[test]
    fn a_longer_file_is_asked_for_longer() {
        let ms = |gib: u64| ask_for(gib << 30).as_millis();
        assert_eq!([ms(0), ms(1), ms(2), ms(8)], [500, 500, 512, 2048]);
    }

    /// The real kernel, without any rights: a memfd is a file on the kernel's own tmpfs, which gives
    /// small pages unless told otherwise.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_in_small_pages_is_seen_and_asked_for() {
        use std::os::fd::FromRawFd;
        use std::os::unix::fs::FileExt;
        if crate::thp::size() != Some(PAGE) {
            return;
        }
        // SAFETY: a literal name; the descriptor is ours from here on.
        let f = unsafe {
            let fd = libc::memfd_create(c"hot".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            File::from_raw_fd(fd)
        };
        f.set_len(6 * PAGE).unwrap();
        // A block full of data, a hole, one with data near its end, one near its start, two holes.
        f.write_all_at(&vec![7; PAGE as usize], 0).unwrap();
        f.write_all_at(&[8; 100], 3 * PAGE - 200).unwrap();
        f.write_all_at(&[9; 100], 3 * PAGE + 5).unwrap();
        let whole = || {
            let mut b = vec![0; 6 * PAGE as usize];
            f.read_exact_at(&mut b, 0).unwrap();
            b
        };
        let data = whole();
        let blocks = |f| {
            use std::os::unix::fs::MetadataExt;
            File::metadata(f).unwrap().blocks() * 512
        };
        let held = blocks(&f);
        let before = measure(&f).unwrap();
        assert_eq!(before.blocks, 3);
        assert_eq!(blocks(&f), held, "looking fills no hole");
        let s = settle(&f).unwrap();
        assert_eq!((s.before, s.after.blocks), (before, 3));
        assert!(s.after.huge >= before.huge);
        assert_eq!(whole(), data, "the same bytes, whatever pages they are in");
        assert_eq!(measure(&f).unwrap(), s.after, "what it got, it has");
        if crate::thp::collapses() == Some(true) {
            assert!(s.after.huge > 0, "{s:?}");
        }
        if s.after.is_whole() {
            assert_eq!(blocks(&f), 3 * PAGE, "and the holes are still holes");
        }
        // Nothing there: nothing to ask for.
        f.set_len(0).unwrap();
        assert_eq!(settle(&f).unwrap().after, Share::default());
    }
}
