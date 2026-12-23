//! A virtqueue (virtio 1.2, split rings): requests the guest's driver leaves in its memory, and the
//! answers put back beside them.
//!
//! Every index, length and address in it is the guest's word, so each is checked: a ring that
//! points outside of the guest, or a chain that never ends, is a [`Bad`] queue.

use crate::mem::{Bad, GuestMem};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{Ordering, fence};

/// The most entries a queue may have.
pub const MAX: u16 = 256;

/// Descriptor flags: another buffer follows; the device writes to it.
const NEXT: u16 = 1;
const WRITE: u16 = 2;
/// The driver's flag on its ring: it looks by itself, no interrupt needed.
const NO_INTERRUPT: u16 = 1;

/// One ring as the driver set it up, and how far this side has read it. A snapshot keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queue {
    pub num: u16,
    pub ready: bool,
    /// The guest addresses of the descriptors, the driver's ring and the device's.
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    /// The next entry of the driver's ring to take.
    pub next: u16,
}

/// A buffer of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buf {
    pub addr: u64,
    pub len: u32,
    /// For the device to write to; else it only reads it.
    pub write: bool,
}

/// A request: its head's index, which its answer names, and its buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    pub head: u16,
    pub bufs: Vec<Buf>,
}

impl Chain {
    /// How many bytes the device may write.
    pub fn room(&self) -> usize {
        self.bufs.iter().filter(|b| b.write).map(|b| b.len as usize).sum()
    }

    /// Everything the driver wrote, in one piece, `most` bytes at most.
    pub fn read(&self, mem: &GuestMem, most: usize) -> Result<Vec<u8>, Bad> {
        let bufs = || self.bufs.iter().filter(|b| !b.write);
        let len: usize = bufs().map(|b| b.len as usize).sum();
        if len > most {
            return Err(Bad(format!("a request of {len} bytes, more than {most}")));
        }
        let mut out = vec![0; len];
        let mut at = 0;
        for b in bufs() {
            let end = at + b.len as usize;
            mem.get(b.addr, &mut out[at..end])?;
            at = end;
        }
        Ok(out)
    }

    /// Fills the device's buffers from `data`; how much of it fit.
    pub fn write(&self, mem: &GuestMem, data: &[u8]) -> Result<usize, Bad> {
        let mut at = 0;
        for b in self.bufs.iter().filter(|b| b.write) {
            let n = (data.len() - at).min(b.len as usize);
            mem.put(b.addr, &data[at..at + n])?;
            at += n;
        }
        Ok(at)
    }
}

impl Queue {
    fn slot(&self, i: u16) -> u64 {
        u64::from(i % self.num)
    }

    /// The next request, if there is one.
    pub fn pop(&mut self, mem: &GuestMem) -> Result<Option<Chain>, Bad> {
        if !self.ready {
            return Ok(None);
        }
        if !self.num.is_power_of_two() || self.num > MAX {
            return Err(Bad(format!("a queue of {} entries", self.num)));
        }
        let end: u16 = mem.read(self.avail.wrapping_add(2))?;
        fence(Ordering::Acquire); // what the entries say was written before the index
        if end == self.next {
            return Ok(None);
        }
        if end.wrapping_sub(self.next) > self.num {
            return Err(Bad(format!(
                "its driver is at entry {end}, the device at {}",
                self.next
            )));
        }
        let head: u16 = mem.read(self.avail.wrapping_add(4 + 2 * self.slot(self.next)))?;
        let mut bufs = Vec::new();
        let mut i = head;
        loop {
            if i >= self.num || bufs.len() >= usize::from(self.num) {
                return Err(Bad(format!("request {head} has no end")));
            }
            let d = self.desc.wrapping_add(16 * u64::from(i));
            let flags: u16 = mem.read(d.wrapping_add(12))?;
            bufs.push(Buf {
                addr: mem.read(d)?,
                len: mem.read(d.wrapping_add(8))?,
                write: flags & WRITE != 0,
            });
            if flags & NEXT == 0 {
                break;
            }
            i = mem.read(d.wrapping_add(14))?;
        }
        self.next = self.next.wrapping_add(1);
        Ok(Some(Chain { head, bufs }))
    }

    /// How many requests the driver has ever offered, as a wrapping count: it moves with each.
    pub fn offered(&self, mem: &GuestMem) -> Result<u16, Bad> {
        mem.read(self.avail.wrapping_add(2))
    }

    /// Leaves the last `n` requests popped for later.
    pub fn unpop(&mut self, n: u16) {
        self.next = self.next.wrapping_sub(n);
    }

    /// Answers requests: each one's head and how many bytes the device wrote. The driver sees all
    /// of them or none.
    pub fn push(&mut self, mem: &GuestMem, done: &[(u16, u32)]) -> Result<(), Bad> {
        let at: u16 = mem.read(self.used.wrapping_add(2))?;
        for (&(head, len), i) in done.iter().zip(0u16..) {
            let e = self.used.wrapping_add(4 + 8 * self.slot(at.wrapping_add(i)));
            mem.write(e, u32::from(head))?;
            mem.write(e.wrapping_add(4), len)?;
        }
        fence(Ordering::Release);
        mem.write(self.used.wrapping_add(2), at.wrapping_add(done.len() as u16))
    }

    /// Answers every request there is, each with `f`, which tells how many bytes it wrote. True: the
    /// driver wants an interrupt for that.
    pub fn serve(
        &mut self,
        mem: &GuestMem,
        mut f: impl FnMut(&Chain) -> Result<u32, Bad>,
    ) -> Result<bool, Bad> {
        let mut any = false;
        while let Some(c) = self.pop(mem)? {
            let wrote = f(&c)?;
            self.push(mem, &[(c.head, wrote)])?;
            any = true;
        }
        Ok(any && self.wants_interrupt(mem)?)
    }

    /// Whether the driver wants an interrupt for what was just pushed.
    pub fn wants_interrupt(&self, mem: &GuestMem) -> Result<bool, Bad> {
        fence(Ordering::SeqCst);
        Ok(mem.read::<u16>(self.avail)? & NO_INTERRUPT == 0)
    }
}

/// The driver's side of a queue, for tests.
#[cfg(test)]
pub mod testkit {
    use super::*;

    pub const START: u64 = 0x8000_0000;

    /// Memory for a few queues and their buffers.
    pub fn mem() -> GuestMem {
        GuestMem::map(START, 1 << 20, None).unwrap()
    }

    /// A driver's queue at `at`: 1 KiB for its rings, its descriptors handed out in order.
    #[derive(Debug)]
    pub struct Driver {
        pub q: Queue,
        next_desc: u16,
        avail: u16,
        pub seen: u16,
    }

    impl Driver {
        pub fn new(at: u64, num: u16) -> Driver {
            let q = Queue {
                num,
                ready: true,
                desc: at,
                avail: at + 0x1000,
                used: at + 0x1800,
                next: 0,
            };
            Driver {
                q,
                next_desc: 0,
                avail: 0,
                seen: 0,
            }
        }

        /// Offers a request made of `bufs`; its head.
        pub fn offer(&mut self, m: &GuestMem, bufs: &[Buf]) -> u16 {
            let head = self.next_desc % self.q.num;
            for (i, b) in bufs.iter().enumerate() {
                let me = self.next_desc % self.q.num;
                self.next_desc = self.next_desc.wrapping_add(1);
                let more = i + 1 < bufs.len();
                let d = self.q.desc + 16 * u64::from(me);
                m.write(d, b.addr).unwrap();
                m.write(d + 8, b.len).unwrap();
                m.write(d + 12, (u16::from(more) * NEXT) | (u16::from(b.write) * WRITE))
                    .unwrap();
                m.write(d + 14, (me + 1) % self.q.num).unwrap();
            }
            m.write(self.q.avail + 4 + 2 * u64::from(self.avail % self.q.num), head)
                .unwrap();
            self.avail = self.avail.wrapping_add(1);
            m.write(self.q.avail + 2, self.avail).unwrap();
            head
        }

        /// The answers since the last look: head and length.
        pub fn answers(&mut self, m: &GuestMem) -> Vec<(u16, u32)> {
            let end: u16 = m.read(self.q.used + 2).unwrap();
            let mut out = Vec::new();
            while self.seen != end {
                let e = self.q.used + 4 + 8 * u64::from(self.seen % self.q.num);
                out.push((m.read::<u32>(e).unwrap() as u16, m.read(e + 4).unwrap()));
                self.seen = self.seen.wrapping_add(1);
            }
            out
        }
    }

    pub fn buf(addr: u64, len: u32, write: bool) -> Buf {
        Buf { addr, len, write }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

    const DATA: u64 = START + 0x1_0000;

    #[test]
    fn requests_come_in_order_and_their_answers_go_back() {
        let m = mem();
        let mut d = Driver::new(START, 8);
        assert_eq!(d.q.pop(&m).unwrap(), None);
        m.put(DATA, b"hello").unwrap();
        let bufs = [
            buf(DATA, 5, false),
            buf(DATA + 16, 4, true),
            buf(DATA + 32, 4, true),
        ];
        let a = d.offer(&m, &bufs);
        let b = d.offer(&m, &[buf(DATA + 64, 8, true)]);
        let c = d.q.pop(&m).unwrap().unwrap();
        assert_eq!((c.head, c.room()), (a, 8));
        assert_eq!(c.bufs, bufs);
        assert_eq!(c.read(&m, 5).unwrap(), b"hello");
        assert!(c.read(&m, 4).unwrap_err().to_string().contains("more than 4"));
        assert_eq!(c.write(&m, b"sixsix").unwrap(), 6);
        let mut out = [0; 4];
        m.get(DATA + 16, &mut out).unwrap();
        assert_eq!(&out, b"sixs");
        m.get(DATA + 32, &mut out).unwrap();
        assert_eq!(&out, b"ix\0\0");
        assert_eq!(c.write(&m, b"more than eight").unwrap(), 8);
        let e = d.q.pop(&m).unwrap().unwrap();
        d.q.push(&m, &[(c.head, 6), (e.head, 0)]).unwrap();
        assert_eq!(d.answers(&m), [(a, 6), (b, 0)]);
        assert_eq!(d.q.pop(&m).unwrap(), None);
    }

    #[test]
    fn a_ring_goes_round_and_an_unpopped_request_comes_again() {
        let m = mem();
        let mut d = Driver::new(START, 4);
        for i in 0..70_000u32 {
            let h = d.offer(&m, &[buf(DATA, 1, true)]);
            let c = d.q.pop(&m).unwrap().unwrap();
            assert_eq!(c.head, h);
            if i % 1000 == 0 {
                d.q.unpop(1);
                assert_eq!(d.q.pop(&m).unwrap().unwrap(), c);
            }
            d.q.push(&m, &[(h, i)]).unwrap();
            assert_eq!(d.answers(&m), [(h, i)]);
        }
    }

    #[test]
    fn interrupts_only_when_the_driver_wants_them() {
        let m = mem();
        let mut d = Driver::new(START, 4);
        let two = |d: &mut Driver| [1, 2].map(|n| d.offer(&m, &[buf(DATA, n, true)]));
        let [a, b] = two(&mut d);
        let room = |c: &Chain| Ok(c.room() as u32);
        assert!(d.q.serve(&m, room).unwrap());
        assert_eq!(d.answers(&m), [(a, 1), (b, 2)]);
        assert!(!d.q.serve(&m, room).unwrap(), "there was nothing");
        m.write(d.q.avail, NO_INTERRUPT).unwrap();
        two(&mut d);
        assert!(!d.q.serve(&m, room).unwrap());
        assert_eq!(d.answers(&m).len(), 2);
        // What fails stays unanswered.
        two(&mut d);
        assert!(d.q.serve(&m, |_| Err(Bad("no".into()))).is_err());
        assert_eq!(d.answers(&m), []);
    }

    #[test]
    fn a_queue_that_makes_no_sense_is_refused() {
        let m = mem();
        let fresh = || {
            let mut d = Driver::new(START, 4);
            m.zero(START, 0x2000).unwrap();
            d.offer(&m, &[buf(DATA, 1, true)]);
            d
        };
        let why = |mut d: Driver| d.q.pop(&m).unwrap_err().to_string();

        for num in [0, 3, 512] {
            let mut d = fresh();
            d.q.num = num;
            assert_eq!(why(d), format!("a queue of {num} entries"));
        }
        let mut d = fresh();
        d.q.avail = START + (1 << 20) - 2;
        assert!(why(d).contains("not in the guest's memory"));
        let mut d = fresh();
        d.q.desc = u64::MAX - 7;
        assert!(why(d).contains("not in the guest's memory"));
        // The driver's index ran away.
        let d = fresh();
        m.write(d.q.avail + 2, 9u16).unwrap();
        assert_eq!(why(d), "its driver is at entry 9, the device at 0");
        // A head that is no descriptor, a chain that leaves the table, and one that goes in a circle.
        let d = fresh();
        m.write(d.q.avail + 4, 4u16).unwrap();
        assert_eq!(why(d), "request 4 has no end");
        for next in [77u16, 0] {
            let d = fresh();
            m.write(d.q.desc + 12, NEXT).unwrap();
            m.write(d.q.desc + 14, next).unwrap();
            assert_eq!(why(d), "request 0 has no end");
        }
        // A queue that is off has nothing to say, however broken.
        let mut d = fresh();
        d.q.ready = false;
        d.q.num = 0;
        assert_eq!(d.q.pop(&m).unwrap(), None);
    }
}
