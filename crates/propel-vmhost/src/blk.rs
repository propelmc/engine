//! The guest's disks: an image file each, read and written as the guest asks, straight between the
//! file and its memory.
//!
//! A flush gives the drive everything written so far, and an order: after a power cut nothing that was
//! written later is there without it. So a file system on the disk is whole after anything, and has
//! lost nothing after a crash of the guest, its host or macOS; a power cut can take the last moments
//! that the drive itself hadn't written yet. Waiting for those (`F_FULLFSYNC`) would cost
//! milliseconds at each of a server's many flushes.

use crate::device::Device;
use crate::mem::{Bad, GuestMem};
use crate::queue::{Buf, Chain, Queue};
use std::fs::File;
use std::os::fd::AsRawFd;

const SECTOR: u64 = 512;
/// Feature bits: a limit on a request's pieces, read-only, flush.
const SEG_MAX: u64 = 1 << 2;
const RO: u64 = 1 << 5;
const FLUSH: u64 = 1 << 9;
/// A request's pieces: the queue's entries less its header and its status.
const PIECES: u32 = crate::queue::MAX as u32 - 2;
/// The most bytes of one request, far beyond what a driver asks for: a CPU of the guest waits for it,
/// and whoever pauses the VM waits for that CPU.
const LARGEST: u64 = 64 << 20;

const READ: u32 = 0;
const WRITE: u32 = 1;
const SYNC: u32 = 4;
const GET_ID: u32 = 8;

const OK: u8 = 0;
const FAILED: u8 = 1;
const UNKNOWN: u8 = 2;

/// A disk.
#[derive(Debug)]
pub struct Blk {
    file: File,
    sectors: u64,
    read_only: bool,
}

impl Blk {
    /// The image in `file`; a part of a sector at its end is no part of the disk.
    pub fn new(file: File, read_only: bool) -> std::io::Result<Blk> {
        let sectors = file.metadata()?.len() / SECTOR;
        Ok(Blk {
            file,
            sectors,
            read_only,
        })
    }

    /// Does what one request asks for; how many bytes the guest got.
    fn answer(&self, c: &Chain, mem: &GuestMem) -> Result<u32, Bad> {
        let ([head, data @ .., status], true) = (&c.bufs[..], c.bufs.len() >= 2) else {
            return Err(Bad("a disk request without a header or a status".into()));
        };
        if head.len < 16 || head.write || status.len == 0 || !status.write {
            return Err(Bad("a disk request with a wrong header or status".into()));
        }
        mem.at(status.addr, status.len.into())?;
        let mut h = [0; 16];
        mem.get(head.addr, &mut h)?;
        let kind = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
        let sector = u64::from_le_bytes([h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]]);
        let mut wrote = 1;
        let answer = match kind {
            READ | WRITE if kind == WRITE && self.read_only => FAILED,
            READ | WRITE if data.iter().map(|b| u64::from(b.len)).sum::<u64>() > LARGEST => FAILED,
            READ | WRITE => {
                let (moved, all) = self.data(kind, sector, data, mem)?;
                if kind == READ {
                    wrote += moved;
                }
                if all { OK } else { FAILED }
            }
            SYNC => {
                if self.read_only || sync(&self.file) {
                    OK
                } else {
                    FAILED
                }
            }
            GET_ID => match data {
                [b] if b.write => {
                    let mut id = [0; 20];
                    id[..6].copy_from_slice(b"propel");
                    let n = b.len.min(20);
                    mem.put(b.addr, &id[..n as usize])?;
                    wrote += n;
                    OK
                }
                _ => FAILED,
            },
            _ => UNKNOWN,
        };
        mem.put(status.addr + u64::from(status.len) - 1, &[answer])?;
        Ok(wrote)
    }

    /// Reads or writes (`kind`) the pieces of one request, from `sector` on: how many bytes, and whether
    /// that was all of them.
    fn data(&self, kind: u32, sector: u64, pieces: &[Buf], mem: &GuestMem) -> Result<(u32, bool), Bad> {
        let mut at = sector.checked_mul(SECTOR);
        let mut moved = 0;
        for b in pieces {
            if b.write != (kind == READ) {
                return Err(Bad("a disk request whose data goes the wrong way".into()));
            }
            let p = mem.at(b.addr, b.len.into())?;
            let end = at.and_then(|a| a.checked_add(b.len.into()));
            let (Some(from), Some(to)) = (at, end.filter(|e| *e <= self.sectors * SECTOR)) else {
                return Ok((moved, false));
            };
            if !self.transfer(kind, p, b.len as usize, from) {
                return Ok((moved, false));
            }
            moved += b.len;
            at = Some(to);
        }
        Ok((moved, true))
    }

    /// Moves `len` bytes between the file at `at` and the guest's memory at `p`, all of them.
    fn transfer(&self, kind: u32, p: *mut u8, len: usize, at: u64) -> bool {
        let fd = self.file.as_raw_fd();
        let mut done = 0;
        while done < len {
            let off = (at + done as u64).cast_signed();
            // SAFETY: `p..p+len` was checked to be the guest's memory, and stays mapped.
            let n = unsafe {
                let p = p.add(done).cast();
                if kind == READ {
                    libc::pread(fd, p, len - done, off)
                } else {
                    libc::pwrite(fd, p, len - done, off)
                }
            };
            match usize::try_from(n) {
                Ok(0) => return false,
                Ok(n) => done += n,
                Err(_) if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        true
    }
}

/// Gives the drive what was written so far, before anything that is written later.
fn sync(f: &File) -> bool {
    // SAFETY: calls on an open file.
    unsafe {
        #[cfg(target_os = "macos")]
        if libc::fcntl(f.as_raw_fd(), libc::F_BARRIERFSYNC) == 0 {
            return true;
        } else if !matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL)
        ) {
            return false; // it failed, which a second try would hide
        }
        libc::fsync(f.as_raw_fd()) == 0
    }
}

impl Device for Blk {
    const ID: u32 = 2;
    const QUEUES: usize = 1;

    fn features(&self) -> u64 {
        SEG_MAX | FLUSH | if self.read_only { RO } else { 0 }
    }

    fn config(&self) -> Vec<u8> {
        let mut c = self.sectors.to_le_bytes().to_vec();
        c.extend(0u32.to_le_bytes()); // no limit on a piece's size
        c.extend(PIECES.to_le_bytes());
        c
    }

    fn notify(&mut self, _: usize, queues: &mut [Queue], mem: &GuestMem) -> Result<bool, Bad> {
        queues[0].serve(mem, |c| self.answer(c, mem))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::testkit::{Driver, START, buf, mem};
    use std::io::{Read, Seek, SeekFrom, Write};

    const HEAD: u64 = START + 0x8000;
    const STATUS: u64 = HEAD + 16;
    const DATA: u64 = START + 0x1_0000;

    struct Rig {
        d: Blk,
        m: GuestMem,
        q: Driver,
    }

    fn rig(read_only: bool) -> Rig {
        let mut f = tempfile::tempfile().unwrap();
        // Four sectors, and a piece of a fifth.
        f.write_all(&(0..2100u32).map(|i| (i / 512) as u8 + 1).collect::<Vec<_>>())
            .unwrap();
        Rig {
            d: Blk::new(f, read_only).unwrap(),
            m: mem(),
            q: Driver::new(START, 16),
        }
    }

    impl Rig {
        /// One request; the length its answer tells and its status.
        fn ask(&mut self, kind: u32, sector: u64, data: &[crate::queue::Buf]) -> Result<(u32, u8), Bad> {
            self.m.write(HEAD, kind).unwrap();
            self.m.write(HEAD + 8, sector).unwrap();
            self.m.put(STATUS, &[99]).unwrap();
            let mut bufs = vec![buf(HEAD, 16, false)];
            bufs.extend(data);
            bufs.push(buf(STATUS, 1, true));
            let h = self.q.offer(&self.m, &bufs);
            assert!(self.d.notify(0, std::slice::from_mut(&mut self.q.q), &self.m)?);
            let a = self.q.answers(&self.m);
            assert_eq!((a.len(), a[0].0), (1, h));
            let mut s = [0];
            self.m.get(STATUS, &mut s).unwrap();
            Ok((a[0].1, s[0]))
        }
        fn guest(&self, at: u64, n: usize) -> Vec<u8> {
            let mut b = vec![0; n];
            self.m.get(at, &mut b).unwrap();
            b
        }
    }

    #[test]
    fn reads_and_writes_go_to_the_file() {
        let mut r = rig(false);
        assert_eq!(r.d.features(), SEG_MAX | FLUSH);
        assert_eq!(&r.d.config()[..8], &4u64.to_le_bytes());
        let two = [buf(DATA, 512, true), buf(DATA + 4096, 1024, true)];
        assert_eq!(r.ask(READ, 1, &two).unwrap(), (1537, OK));
        assert_eq!(r.guest(DATA, 512), [2; 512]);
        assert_eq!(r.guest(DATA + 4096, 513), [vec![3; 512], vec![4]].concat());
        r.m.put(DATA, &[9; 512]).unwrap();
        assert_eq!(r.ask(WRITE, 3, &[buf(DATA, 512, false)]).unwrap(), (1, OK));
        assert_eq!(r.ask(SYNC, 0, &[]).unwrap(), (1, OK));
        let mut all = vec![];
        r.d.file.seek(SeekFrom::Start(0)).unwrap();
        r.d.file.read_to_end(&mut all).unwrap();
        assert_eq!(
            (all.len(), all[1535], all[1536], all[2047], all[2048]),
            (2100, 3, 9, 9, 5)
        );
    }

    #[test]
    fn what_the_disk_cannot_do_fails_for_the_guest() {
        let mut r = rig(true);
        assert_eq!(r.d.features(), SEG_MAX | FLUSH | RO);
        assert_eq!(r.ask(WRITE, 0, &[buf(DATA, 512, false)]).unwrap(), (1, FAILED));
        assert_eq!(r.ask(SYNC, 0, &[]).unwrap(), (1, OK));
        // Past its end, from inside, from outside, and where the number runs over.
        for s in [3, 4, u64::MAX / 512, u64::MAX] {
            assert_eq!(
                r.ask(READ, s, &[buf(DATA, 1024, true)]).unwrap(),
                (1, FAILED),
                "{s}"
            );
        }
        assert_eq!(r.ask(77, 0, &[]).unwrap(), (1, UNKNOWN));
        assert_eq!(r.ask(GET_ID, 0, &[buf(DATA, 20, true)]).unwrap(), (21, OK));
        assert_eq!(&r.guest(DATA, 7), b"propel\0");
        assert_eq!(r.ask(GET_ID, 0, &[]).unwrap(), (1, FAILED));
        // More at once than any driver asks for, on a disk that has it.
        r.d.sectors = LARGEST;
        let big = buf(DATA, LARGEST as u32 / 2 + 1, true);
        assert_eq!(r.ask(READ, 0, &[big, big]).unwrap(), (1, FAILED));
        // A file that got shorter meanwhile.
        r.d.file.set_len(100).unwrap();
        assert_eq!(r.ask(READ, 0, &[buf(DATA, 512, true)]).unwrap(), (1, FAILED));
    }

    #[test]
    fn a_request_that_makes_no_sense_stops_the_disk() {
        let out = [buf(START - 4096, 512, true)];
        assert!(rig(false).ask(READ, 0, &out).is_err());
        assert!(rig(false).ask(READ, 0, &[buf(DATA, 512, false)]).is_err());
        assert!(rig(false).ask(WRITE, 0, &[buf(DATA, 512, true)]).is_err());
        for bufs in [
            vec![buf(HEAD, 16, false)],
            vec![buf(HEAD, 8, false), buf(STATUS, 1, true)],
            vec![buf(HEAD, 16, false), buf(STATUS, 1, false)],
            vec![buf(HEAD, 16, false), buf(STATUS, 0, true)],
            // A status whose end is past every address.
            vec![buf(HEAD, 16, false), buf(u64::MAX, 2, true)],
        ] {
            let mut r = rig(false);
            r.q.offer(&r.m, &bufs);
            assert!(r.d.notify(0, std::slice::from_mut(&mut r.q.q), &r.m).is_err());
        }
    }
}
