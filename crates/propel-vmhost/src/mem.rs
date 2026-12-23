//! The guest's memory as the host reaches it: every access is checked against its bounds.
//!
//! The guest is not trusted. Whatever address its drivers hand over goes through [`GuestMem`],
//! which answers [`Bad`] for one outside of its memory instead of touching the host's own. A
//! running guest changes this memory at any time, so nothing here lends out a Rust reference to
//! it: values and bytes are copied in and out, or a checked raw pointer is handed to a system call.
//! A copy that the guest writes to meanwhile holds any mix of old and new bytes, which is all that
//! happens on the machines this runs on (the language has no word for it): so whatever is checked is
//! copied first, and the copy is what counts.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

/// The guest's side of a device broke its rules: an address outside of its memory, a queue that
/// makes no sense. It ends that device, never the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bad(pub String);

impl std::fmt::Display for Bad {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for u16 {}
    impl Sealed for u32 {}
    impl Sealed for u64 {}
}

/// A little-endian number shared with the guest: any bit pattern is one.
pub trait Number: sealed::Sealed + Copy {}
impl Number for u16 {}
impl Number for u32 {}
impl Number for u64 {}

/// `len` bytes of guest memory from guest address `start` on, mapped at `base` for as long as this
/// value lives.
#[derive(Debug)]
pub struct GuestMem {
    base: *mut u8,
    start: u64,
    len: u64,
}

// SAFETY: a plain mapping, which the guest's CPUs write to at any time anyway: every access is
// volatile or a raw copy, none goes through a reference.
unsafe impl Send for GuestMem {}
// SAFETY: as above.
unsafe impl Sync for GuestMem {}

impl GuestMem {
    /// Maps `len` bytes for guest address `start`: zeroes, or `from`'s content, which stays shared
    /// with everyone else who maps it until this guest writes to a page.
    pub fn map(start: u64, len: u64, from: Option<&File>) -> io::Result<GuestMem> {
        let (flags, fd) = match from {
            None => (libc::MAP_PRIVATE | libc::MAP_ANON, -1),
            Some(f) => {
                let there = f.metadata()?.len();
                if there != len {
                    // Reading past a file's end would kill this process (SIGBUS).
                    return Err(io::Error::other(format!(
                        "the memory file holds {there} bytes, not {len}"
                    )));
                }
                (libc::MAP_PRIVATE, f.as_raw_fd())
            }
        };
        let size = usize::try_from(len).map_err(io::Error::other)?;
        // SAFETY: a new private mapping at an address of the kernel's choice.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(GuestMem {
            base: p.cast(),
            start,
            len,
        })
    }

    /// The guest address of its first byte.
    pub fn start(&self) -> u64 {
        self.start
    }

    /// How many bytes it has.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether guest address `addr` is one of its bytes.
    pub fn has(&self, addr: u64) -> bool {
        addr.checked_sub(self.start).is_some_and(|off| off < self.len)
    }

    /// Where `len` bytes at guest address `addr` are in this process. For a system call: the guest
    /// may write there at any time.
    pub fn at(&self, addr: u64, len: u64) -> Result<*mut u8, Bad> {
        match addr.checked_sub(self.start) {
            // SAFETY: the offset is within the mapping.
            Some(off) if off <= self.len && len <= self.len - off => {
                Ok(unsafe { self.base.add(off as usize) })
            }
            _ => Err(Bad(format!(
                "{len} bytes at {addr:#x} are not in the guest's memory"
            ))),
        }
    }

    fn number<T: Number>(&self, addr: u64) -> Result<*mut T, Bad> {
        let p = self.at(addr, size_of::<T>() as u64)?.cast::<T>();
        if p.is_aligned() {
            Ok(p)
        } else {
            Err(Bad(format!("a number at {addr:#x} is not aligned")))
        }
    }

    /// The number at `addr`.
    pub fn read<T: Number>(&self, addr: u64) -> Result<T, Bad> {
        // SAFETY: checked and aligned; any bits are a number.
        Ok(unsafe { self.number::<T>(addr)?.read_volatile() })
    }

    /// Puts the number `v` at `addr`.
    pub fn write<T: Number>(&self, addr: u64, v: T) -> Result<(), Bad> {
        // SAFETY: checked and aligned.
        unsafe { self.number::<T>(addr)?.write_volatile(v) };
        Ok(())
    }

    /// Copies `from` into the guest at `addr`.
    pub fn put(&self, addr: u64, from: &[u8]) -> Result<(), Bad> {
        let p = self.at(addr, from.len() as u64)?;
        // SAFETY: checked; a slice of this process never overlaps the guest's mapping.
        unsafe { std::ptr::copy_nonoverlapping(from.as_ptr(), p, from.len()) };
        Ok(())
    }

    /// Fills `to` from the guest's bytes at `addr`.
    pub fn get(&self, addr: u64, to: &mut [u8]) -> Result<(), Bad> {
        let p = self.at(addr, to.len() as u64)?;
        // SAFETY: as in `put`.
        unsafe { std::ptr::copy_nonoverlapping(p, to.as_mut_ptr(), to.len()) };
        Ok(())
    }

    /// Clears `len` bytes at `addr`.
    pub fn zero(&self, addr: u64, len: u64) -> Result<(), Bad> {
        let p = self.at(addr, len)?;
        // SAFETY: checked.
        unsafe { std::ptr::write_bytes(p, 0, len as usize) };
        Ok(())
    }
}

impl Drop for GuestMem {
    fn drop(&mut self) {
        // SAFETY: this value's own mapping, of exactly this length, which nobody can reach any more.
        unsafe { libc::munmap(self.base.cast(), self.len as usize) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const START: u64 = 0x8000_0000;
    const LEN: u64 = 64 << 10;

    fn mem() -> GuestMem {
        GuestMem::map(START, LEN, None).unwrap()
    }

    #[test]
    fn numbers_and_bytes_come_back_as_they_were_written() {
        let m = mem();
        assert_eq!((m.start(), m.len()), (START, LEN));
        m.write(START + 8, 0x1122_3344_5566_7788u64).unwrap();
        assert_eq!(m.read::<u64>(START + 8).unwrap(), 0x1122_3344_5566_7788);
        assert_eq!(m.read::<u32>(START + 8).unwrap(), 0x5566_7788);
        assert_eq!(m.read::<u16>(START + 14).unwrap(), 0x1122);
        m.put(START + LEN - 3, b"end").unwrap();
        let mut b = [0; 3];
        m.get(START + LEN - 3, &mut b).unwrap();
        assert_eq!(&b, b"end");
        m.zero(START + LEN - 3, 2).unwrap();
        m.get(START + LEN - 3, &mut b).unwrap();
        assert_eq!(&b, b"\0\0d");
    }

    #[test]
    fn nothing_outside_of_the_guest_is_reachable() {
        let m = mem();
        for (addr, len) in [
            (START - 1, 1),
            (0, 1),
            (START + LEN, 1),
            (START + LEN - 1, 2),
            (START, LEN + 1),
            (START + 1, u64::MAX),
            (u64::MAX, 1),
        ] {
            assert!(m.at(addr, len).is_err(), "{addr:#x}+{len:#x}");
        }
        // Nothing at the very end is still inside.
        assert!(m.at(START + LEN, 0).is_ok());
        let has = [START - 1, START, START + LEN - 1, START + LEN].map(|a| m.has(a));
        assert_eq!(has, [false, true, true, false]);
        let e = m.read::<u64>(START + LEN - 4).unwrap_err();
        assert_eq!(
            e.to_string(),
            "8 bytes at 0x8000fffc are not in the guest's memory"
        );
        assert!(m.put(START + LEN - 1, b"ab").is_err());
        assert!(m.get(START - 1, &mut [0]).is_err());
        assert!(m.zero(START, LEN + 1).is_err());
        assert!(
            m.write(START + 2, 1u32)
                .unwrap_err()
                .to_string()
                .contains("aligned")
        );
    }

    #[test]
    fn a_file_is_shared_until_the_guest_writes() {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&vec![7; LEN as usize]).unwrap();
        let (a, b) = (
            GuestMem::map(START, LEN, Some(&f)).unwrap(),
            GuestMem::map(START, LEN, Some(&f)).unwrap(),
        );
        a.write(START, 9u16).unwrap();
        assert_eq!(a.read::<u16>(START).unwrap(), 9);
        assert_eq!(b.read::<u16>(START).unwrap(), 0x0707);
        let e = GuestMem::map(START, LEN * 2, Some(&f)).unwrap_err();
        assert!(e.to_string().contains("holds 65536 bytes, not 131072"), "{e}");
    }
}
