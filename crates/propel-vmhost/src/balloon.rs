//! Free page reporting: the guest tells which of its pages are free, and the host takes their
//! memory back until they are used again. The balloon it is a part of never inflates.

use crate::device::Device;
use crate::mem::{Bad, GuestMem};
use crate::queue::Queue;

/// Feature bits: free pages keep their content, which the guest expects to be zeroes (a guest that
/// clears pages as it frees them reports none without this), and reporting itself.
const PAGE_POISON: u64 = 1 << 4;
const REPORTING: u64 = 1 << 5;
/// The queue with free pages; the two before it inflate and deflate.
const FREE: usize = 2;

/// Takes back the memory of free pages; they read as zeroes from then on.
pub type TakeBack = Box<dyn FnMut(&GuestMem, u64, u64) -> Result<(), Bad> + Send>;

pub struct Balloon(pub TakeBack);

impl std::fmt::Debug for Balloon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Balloon")
    }
}

impl Device for Balloon {
    const ID: u32 = 5;
    const QUEUES: usize = 3;

    fn features(&self) -> u64 {
        PAGE_POISON | REPORTING
    }

    fn config(&self) -> Vec<u8> {
        vec![0; 16] // no pages wanted, none given, no hints, poison 0
    }

    fn notify(&mut self, i: usize, queues: &mut [Queue], mem: &GuestMem) -> Result<bool, Bad> {
        queues[i].serve(mem, |c| {
            if i == FREE {
                for b in &c.bufs {
                    self.0(mem, b.addr, b.len.into())?;
                }
            }
            Ok(0)
        })
    }
}

/// What of `len` bytes at `addr` are whole pages of `page` bytes (start and length); the rest is
/// cleared here, as free memory must read as zeroes too.
pub fn whole_pages(mem: &GuestMem, addr: u64, len: u64, page: u64) -> Result<Option<(u64, u64)>, Bad> {
    mem.at(addr, len)?;
    let end = addr + len;
    let (a, e) = (addr.next_multiple_of(page), end / page * page);
    if a >= e {
        mem.zero(addr, len)?;
        return Ok(None);
    }
    mem.zero(addr, a - addr)?;
    mem.zero(e, end - e)?;
    Ok(Some((a, e - a)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::testkit::{Driver, START, buf, mem};
    use std::sync::{Arc, Mutex};

    #[test]
    fn only_reported_pages_are_taken_back() {
        let m = mem();
        let seen: Arc<Mutex<Vec<(u64, u64)>>> = Arc::default();
        let tell = seen.clone();
        let mut b = Balloon(Box::new(move |m, a, n| {
            m.at(a, n)?;
            tell.lock().unwrap().push((a, n));
            Ok(())
        }));
        assert_eq!((b.features(), b.config().len()), (0b11_0000, 16));
        let mut qs: Vec<Driver> = (0..3).map(|i| Driver::new(START + i * 0x2000, 8)).collect();
        let at = START + 0x4_0000;
        for q in &mut qs {
            q.offer(&m, &[buf(at, 0x4000, true), buf(at + 0x8000, 0x8000, true)]);
        }
        for (i, d) in qs.iter_mut().enumerate() {
            let mut q = vec![d.q.clone(); 3];
            assert!(b.notify(i, &mut q, &m).unwrap());
            assert_eq!(d.answers(&m), [(0, 0)]);
        }
        assert_eq!(*seen.lock().unwrap(), [(at, 0x4000), (at + 0x8000, 0x8000)]);
        let mut d = Driver::new(START, 8);
        m.zero(START, 0x2000).unwrap();
        d.offer(&m, &[buf(START - 0x4000, 0x4000, true)]);
        let mut q = vec![d.q.clone(); 3];
        assert!(b.notify(2, &mut q, &m).is_err());
        assert_eq!(format!("{b:?}"), "Balloon");
    }

    #[test]
    fn pieces_of_pages_are_cleared() {
        let m = mem();
        let p = 0x4000;
        let at = START + 4 * p;
        let fill = || m.put(at, &vec![1; 4 * p as usize]).unwrap();
        let byte = |a: u64| {
            let mut b = [0];
            m.get(a, &mut b).unwrap();
            b[0]
        };
        fill();
        assert_eq!(whole_pages(&m, at, 2 * p, p).unwrap(), Some((at, 2 * p)));
        assert_eq!((byte(at), byte(at + p)), (1, 1));
        assert_eq!(whole_pages(&m, at + 0x1000, 2 * p, p).unwrap(), Some((at + p, p)));
        assert_eq!((byte(at + 0xfff), byte(at + 0x1000), byte(at + p - 1)), (1, 0, 0));
        assert_eq!((byte(at + p), byte(at + 2 * p)), (1, 0));
        assert_eq!((byte(at + 2 * p + 0xfff), byte(at + 2 * p + 0x1000)), (0, 1));
        fill();
        assert_eq!(whole_pages(&m, at + 0x1000, 0x2000, p).unwrap(), None);
        assert_eq!(
            (
                byte(at + 0xfff),
                byte(at + 0x1000),
                byte(at + 0x2fff),
                byte(at + 0x3000)
            ),
            (1, 0, 0, 1)
        );
        assert!(whole_pages(&m, START - p, p, p).is_err());
    }
}
