//! A snapshot on disk: two files.
//!
//! - **vmstate**: one line of JSON ([`State`]: the CPUs, the devices' registers), then the
//!   interrupt controller's own state, as Apple's framework gives it.
//! - **mem**: the guest's memory, as large as it is, with holes where there are only zeroes. VMs
//!   that start from it map it: they share its pages until they write to them.
//!
//! It says nothing about where disks are: whoever restores it names them again, in their order.

use crate::device::Regs;
use crate::mem::GuestMem;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

/// The format of `State` and what this program puts into it: another one doesn't restore. It
/// is part of a snapshot's fingerprint, so change it with the machine too (its devices, their
/// order, its addresses).
pub const FORMAT: u32 = 1;

/// What one CPU holds while it is paused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cpu {
    /// X0–X30, PC, FPCR, FPSR, CPSR.
    pub regs: Vec<u64>,
    /// Q0–Q31, as their low and high half.
    pub vectors: Vec<(u64, u64)>,
    /// System registers and those of its interrupt interface, by the framework's names.
    pub system: Vec<(u16, u64)>,
    pub interrupts: Vec<(u16, u64)>,
    /// What its counter read.
    pub counter: u64,
}

/// The serial console's registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Serial {
    pub interrupts: u8,
    pub line: u8,
    /// Its transmitter is empty, and the guest wants to hear of it.
    pub empty: bool,
}

/// Everything but the memory and the interrupt controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub format: u32,
    /// Bytes of memory.
    pub memory: u64,
    /// Whether each disk is read-only.
    pub disks: Vec<bool>,
    /// Each CPU, `None` while the guest hasn't started it.
    pub cpus: Vec<Option<Cpu>>,
    pub devices: Vec<Regs>,
    pub serial: Serial,
    /// [`crate::net::Link::next_port`].
    pub next_port: u16,
}

impl State {
    /// The vmstate file's content, with the interrupt controller's state.
    pub fn encode(&self, controller: &[u8]) -> io::Result<Vec<u8>> {
        let mut b = serde_json::to_vec(self)?;
        b.push(b'\n');
        b.extend(controller);
        Ok(b)
    }

    /// Reads a vmstate file: the state and the interrupt controller's.
    pub fn decode(b: &[u8]) -> Result<(State, &[u8]), String> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        let end = b.iter().position(|c| *c == b'\n').ok_or("it has no end")?;
        let (line, rest) = (&b[..end], &b[end + 1..]);
        let read = |e: serde_json::Error| e.to_string();
        let Format { format } = serde_json::from_slice(line).map_err(read)?;
        if format != FORMAT {
            return Err(format!("it has format {format}, this program reads {FORMAT}"));
        }
        Ok((serde_json::from_slice(line).map_err(read)?, rest))
    }
}

/// Writes what the guest's memory holds to the file `f`, which holds nothing yet but may have its room
/// already ([`take_room`]), in pages of `page` bytes; how many bytes weren't holes. Pages that are known
/// to be `blank` aren't looked at. Nothing may run in the guest meanwhile.
pub fn save_memory(mem: &GuestMem, f: &File, page: u64, blank: &[bool]) -> io::Result<u64> {
    f.set_len(mem.len())?;
    let bad = |e: crate::mem::Bad| io::Error::other(e.to_string());
    let p = mem.at(mem.start(), mem.len()).map_err(bad)?;
    // SAFETY: all of the guest's memory, which nobody writes to while the VM is paused.
    let all = unsafe { std::slice::from_raw_parts(p, mem.len() as usize) };
    // Runs of pages that are alike: where each ends, and whether it is only zeroes.
    let mut runs: Vec<(usize, bool)> = Vec::new();
    for (i, b) in all.chunks(page as usize).enumerate() {
        let zero = blank.get(i) == Some(&true) || is_zero(b);
        let at = runs.last().map_or(0, |r| r.0);
        match runs.last_mut() {
            Some(r) if r.1 == zero => r.0 += b.len(),
            _ => runs.push((at + b.len(), zero)),
        }
    }
    let (mut from, mut kept) = (0, 0);
    let mut gaps = Vec::new();
    for (end, zero) in runs {
        if zero {
            gaps.push(from..end);
        } else {
            f.write_all_at(&all[from..end], from as u64)?;
            kept += (end - from) as u64;
        }
        from = end;
    }
    for g in gaps {
        keep_hole(f, g.start as u64..g.end as u64)?;
    }
    Ok(kept)
}

/// Takes the room of `len` bytes for the new file `f`, all of it or none (then the error is
/// `StorageFull`). It stays empty, and keeps the room when it is closed; once it is longer, what of it
/// stays unwritten goes back with [`keep_hole`]. (Of a file that has its length already, the room would
/// come after its end.) `false` where the file system, or this system, takes none ahead.
///
/// May take up to a second longer on a Mac that says it has the room but refuses it.
///
/// APFS gives one file five sixths of what is free, no more: see [`room_wanted`].
pub fn take_room(f: &File, len: u64) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    if len > 0 {
        use std::os::fd::AsRawFd;
        let mut room = libc::fstore_t {
            fst_flags: libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: libc::off_t::try_from(len).map_err(|_| io::ErrorKind::InvalidInput)?,
            fst_bytesalloc: 0,
        };
        // SAFETY: an open file and a live argument.
        let take = || match unsafe { libc::fcntl(f.as_raw_fd(), libc::F_PREALLOCATE, &raw mut room) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        };
        match while_there_is_room(|| free(f).is_some_and(|n| n >= room_wanted(len)), take) {
            Ok(()) => return Ok(true),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL)) => {}
            Err(e) => return Err(e),
        }
    }
    let _ = (f, len);
    Ok(false)
}

/// What `take` says, asked again for up to a second while it says that the file system is full and
/// `there_is_room` that it isn't: APFS may refuse the room of a file that was just removed for some
/// milliseconds after it counts it as free. (Whoever makes room would remove the next file for nothing.)
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn while_there_is_room(
    there_is_room: impl Fn() -> bool,
    mut take: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        match take() {
            Err(e) if e.kind() == io::ErrorKind::StorageFull && Instant::now() < until && there_is_room() => {
                std::thread::sleep(Duration::from_millis(5));
            }
            done => return done,
        }
    }
}

/// What is free on the file system of `f`, in bytes, if it says so.
#[cfg(target_os = "macos")]
fn free(f: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    let mut s = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: an open file, and room for the answer, which is only read if it was given.
    let s = unsafe { (libc::fstatvfs(f.as_raw_fd(), s.as_mut_ptr()) == 0).then(|| s.assume_init())? };
    Some(u64::from(s.f_bavail).saturating_mul(s.f_frsize))
}

/// How much must be free for [`take_room`] to take `len` bytes.
pub fn room_wanted(len: u64) -> u64 {
    len.saturating_add(len / 4)
}

/// Makes sure that nothing is written for `gap` of a file that is being made: APFS fills gaps with
/// zeroes by itself (64 MiB in pieces of 64 KiB can take 1 GiB), unless it is told not to. What it is
/// told before the last of the file's data was written it forgets.
pub fn keep_hole(f: &File, gap: std::ops::Range<u64>) -> io::Result<()> {
    /// The file system's block: a hole has whole ones.
    const BLOCK: u64 = 4096;
    let gap = gap.start.next_multiple_of(BLOCK)..gap.end / BLOCK * BLOCK;
    #[cfg(target_os = "macos")]
    if !gap.is_empty() {
        use std::os::fd::AsRawFd;
        let hole = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: gap.start as libc::off_t,
            fp_length: (gap.end - gap.start) as libc::off_t,
        };
        // SAFETY: an open file and a live argument.
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_PUNCHHOLE, &raw const hole) } != 0 {
            let e = io::Error::last_os_error();
            // A file system without holes keeps the zeroes.
            if e.raw_os_error() != Some(libc::ENOTSUP) {
                return Err(e);
            }
        }
    }
    let _ = (f, gap);
    Ok(())
}

/// Whether `b` holds only zeroes (an empty one does).
fn is_zero(b: &[u8]) -> bool {
    // SAFETY: any bytes are a u128.
    let (head, words, tail) = unsafe { b.align_to::<u128>() };
    words.iter().all(|w| *w == 0) && head.iter().chain(tail).all(|c| *c == 0)
}

/// Which pages of `page` bytes of the memory file `f` are holes.
pub fn holes(f: &File, page: u64) -> io::Result<Vec<bool>> {
    holes_within(f, f.metadata()?.len(), page)
}

fn holes_within(f: &File, len: u64, page: u64) -> io::Result<Vec<bool>> {
    use std::os::fd::AsRawFd;
    let mut holes = vec![true; len.div_ceil(page) as usize];
    let seek = |at: u64, what| {
        // SAFETY: lseek on an open file.
        let r = unsafe { libc::lseek(f.as_raw_fd(), at.cast_signed(), what) };
        u64::try_from(r).map_err(|_| io::Error::last_os_error())
    };
    let mut at = 0;
    while at < len {
        let from = match seek(at, libc::SEEK_DATA) {
            Ok(from) => from,
            // Nothing but holes from here on. Any other answer says nothing about them.
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => break,
            Err(e) => return Err(e),
        };
        let to = seek(from, libc::SEEK_HOLE)?.max(from + 1);
        holes[(from / page) as usize..to.div_ceil(page) as usize].fill(false);
        at = to;
    }
    Ok(holes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 0x8000_0000;
    const PAGE: u64 = 16 << 10;

    #[test]
    fn room_that_is_there_is_asked_for_again_until_it_is_given() {
        let asked = |refusals: usize, why: io::ErrorKind, there_is_room: bool| {
            let mut n = 0;
            let done = while_there_is_room(
                || there_is_room,
                || {
                    n += 1;
                    if n > refusals { Ok(()) } else { Err(why.into()) }
                },
            );
            (n, done.map_err(|e| e.kind()))
        };
        let full = io::ErrorKind::StorageFull;
        assert_eq!(asked(0, full, true), (1, Ok(())));
        assert_eq!(
            asked(3, full, true),
            (4, Ok(())),
            "a removed file's isn't back yet"
        );
        assert_eq!(asked(3, full, false), (1, Err(full)), "it is full");
        let other = io::ErrorKind::Unsupported;
        assert_eq!(asked(3, other, true), (1, Err(other)), "that isn't about room");
        let (n, last) = asked(usize::MAX, full, true);
        assert!(n > 1 && last == Err(full), "not for ever: {n} times, {last:?}");
    }

    fn state() -> State {
        State {
            format: FORMAT,
            memory: 1 << 20,
            disks: vec![true, false],
            cpus: vec![
                Some(Cpu {
                    regs: vec![1, u64::MAX],
                    vectors: vec![(1, 2)],
                    system: vec![(0xc080, 3)],
                    interrupts: vec![(0xc665, 4)],
                    counter: 5,
                }),
                None,
            ],
            devices: vec![Regs::default()],
            serial: Serial {
                interrupts: 2,
                line: 3,
                empty: true,
            },
            next_port: 9,
        }
    }

    #[test]
    fn a_state_comes_back_as_it_was() {
        let s = state();
        let b = s.encode(b"the\ncontroller").unwrap();
        assert_eq!(State::decode(&b).unwrap(), (s, &b"the\ncontroller"[..]));
    }

    #[test]
    fn another_format_is_refused_whatever_it_looks_like() {
        let e = State::decode(b"{\"format\":2,\"new\":[]}\n").unwrap_err();
        assert_eq!(e, "it has format 2, this program reads 1");
        assert_eq!(State::decode(b"{\"format\":1").unwrap_err(), "it has no end");
        assert!(State::decode(b"{\"format\":1}\n").unwrap_err().contains("memory"));
        assert!(State::decode(b"nonsense\n").is_err());
    }

    #[test]
    fn memory_is_kept_with_holes_and_read_back() {
        let pages = 512; // enough for any file system to make holes of the zeroes
        let m = GuestMem::map(START, pages * PAGE, None).unwrap();
        // The first page, two in a row with only a byte each, and the last.
        for (page, at) in [(0, 0), (200, PAGE - 1), (201, 7), (pages - 1, PAGE - 1)] {
            m.put(START + page * PAGE + at, &[page as u8 | 1]).unwrap();
        }
        let f = tempfile::tempfile().unwrap();
        assert_eq!(save_memory(&m, &f, PAGE, &[]).unwrap(), 4 * PAGE);
        // Looked at first: on Linux's tmpfs, reading a hole through a mapping fills it.
        let h = holes(&f, PAGE).unwrap();
        let back = GuestMem::map(START, pages * PAGE, Some(&f)).unwrap();
        let (mut a, mut b) = (vec![0; (pages * PAGE) as usize], vec![1; (pages * PAGE) as usize]);
        m.get(START, &mut a).unwrap();
        back.get(START, &mut b).unwrap();
        assert!(a == b);
        assert_eq!(h.len() as u64, pages);
        for i in [0, 200, 201, 511] {
            assert!(!h[i], "{i}");
        }
        // Another file system may keep fewer.
        let kept = h.iter().filter(|h| **h).count();
        assert!(
            kept > 100 && (cfg!(not(target_os = "macos")) || kept == 508),
            "{kept}"
        );
        // Whoever knows that a page is blank isn't doubted.
        let f = tempfile::tempfile().unwrap();
        assert_eq!(save_memory(&m, &f, PAGE, &[true, false]).unwrap(), 3 * PAGE);
    }

    /// (Where the system takes room ahead: macOS.)
    #[test]
    fn a_file_with_its_room_taken_keeps_only_what_is_written() {
        use std::os::unix::fs::MetadataExt;
        const LEN: u64 = 32 << 20;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("mem");
        let f = File::create_new(&p).unwrap();
        let taken = take_room(&f, LEN).unwrap();
        assert_eq!(taken, cfg!(target_os = "macos"));
        let room = |f: &File| f.metadata().unwrap().blocks() * 512;
        assert!(!taken || room(&f) >= LEN);
        assert_eq!(f.metadata().unwrap().len(), 0, "it still is empty");
        drop(f);
        let f = File::options().read(true).write(true).open(&p).unwrap();
        assert!(!taken || room(&f) >= LEN, "kept when it was closed");
        let m = GuestMem::map(START, LEN, None).unwrap();
        m.put(START + 5 * PAGE, &[7; 100]).unwrap();
        assert_eq!(save_memory(&m, &f, PAGE, &[]).unwrap(), PAGE);
        assert!(room(&f) < 1 << 20, "{}", room(&f));
        let mut b = [0; 100];
        f.read_exact_at(&mut b, 5 * PAGE).unwrap();
        assert_eq!(b, [7; 100]);
        // More than there is: nothing is taken.
        if taken {
            let e = take_room(&File::create_new(d.path().join("big")).unwrap(), 1 << 50).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        }
        assert!(!take_room(&f, 0).unwrap());
    }

    #[test]
    fn a_file_without_data_is_one_hole() {
        let f = tempfile::tempfile().unwrap();
        assert_eq!(holes(&f, PAGE).unwrap(), Vec::<bool>::new());
        f.set_len(3 * PAGE + 1).unwrap();
        assert_eq!(holes(&f, PAGE).unwrap(), [true; 4]);
    }

    /// What can't be asked isn't taken for a file without data: its pages would be left out of the next
    /// snapshot.
    #[test]
    fn a_file_that_does_not_say_is_no_hole() {
        let (pipe, _writer) = io::pipe().unwrap();
        let f = File::from(std::os::fd::OwnedFd::from(pipe));
        assert!(holes_within(&f, PAGE, PAGE).is_err());
    }

    #[test]
    fn taking_room_wants_a_quarter_more() {
        assert_eq!(room_wanted(4 << 30), 5 << 30);
        // Five sixths of that is still more than what is taken.
        assert!(room_wanted(1 << 30) / 6 * 5 > 1 << 30);
        assert_eq!((room_wanted(0), room_wanted(u64::MAX)), (0, u64::MAX));
    }
}
