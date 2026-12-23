//! The guest's source of random numbers: the host's own.

use crate::device::Device;
use crate::mem::{Bad, GuestMem};
use crate::queue::Queue;

/// More than any driver asks for at once.
const MOST: usize = 64 << 10;

#[derive(Debug, Default)]
pub struct Rng;

/// Fills `b` with random bytes.
pub fn random(b: &mut [u8]) -> std::io::Result<()> {
    const MOST: usize = 256; // of one call
    for part in b.chunks_mut(MOST) {
        let (at, len) = (part.as_mut_ptr().cast(), part.len());
        // SAFETY: a live buffer and its length; so small a request is never answered in part.
        #[cfg(target_os = "linux")]
        let filled = unsafe { libc::getrandom(at, len, 0) } == len as isize;
        // SAFETY: a live buffer and its length.
        #[cfg(not(target_os = "linux"))]
        let filled = unsafe { libc::getentropy(at, len) } == 0;
        if !filled {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

impl Device for Rng {
    const ID: u32 = 4;
    const QUEUES: usize = 1;

    fn notify(&mut self, _: usize, queues: &mut [Queue], mem: &GuestMem) -> Result<bool, Bad> {
        queues[0].serve(mem, |c| {
            let mut b = vec![0; c.room().min(MOST)];
            random(&mut b).map_err(|e| Bad(format!("no random numbers: {e}")))?;
            Ok(c.write(mem, &b)? as u32)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::testkit::{Driver, START, buf, mem};

    #[test]
    fn every_request_gets_other_numbers() {
        let m = mem();
        let mut d = Driver::new(START, 8);
        let at = START + 0x8000;
        let a = d.offer(&m, &[buf(at, 300, true), buf(at + 512, 212, true)]);
        let b = d.offer(&m, &[buf(at + 1024, 512, true)]);
        let c = d.offer(&m, &[buf(at + 0x1000, 100 << 10, true)]);
        assert!(Rng.notify(0, std::slice::from_mut(&mut d.q), &m).unwrap());
        assert_eq!(d.answers(&m), [(a, 512), (b, 512), (c, 64 << 10)]);
        let mut got = [[0; 300], [0; 300]];
        m.get(at, &mut got[0]).unwrap();
        m.get(at + 1024, &mut got[1]).unwrap();
        assert_ne!(got[0], got[1]);
        // Each part of them: they come 256 at a time.
        assert!(
            got.iter()
                .flat_map(|g| g.chunks(256))
                .all(|p| p.iter().any(|b| *b != 0))
        );
        assert!(!Rng.notify(0, std::slice::from_mut(&mut d.q), &m).unwrap());
    }
}
