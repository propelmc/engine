//! Which of the guest's pages take no memory, and more of them.
//!
//! A page that the guest never wrote to is what lies under it: zeroes, or the snapshot's file. macOS
//! knows which pages were written to ([`written`]) and the file which of its pages are holes, so
//! that nobody has to read a page to find out that it is empty: reading would give it memory.
//!
//! **While pages are replaced the guest has none there.** It said that they are free, but a CPU may
//! still touch one: it stops with a fault in the middle of its memory, waits until the pages are back
//! ([`Pages::replaced`]) and tries again.

use crate::balloon::whole_pages;
use crate::hv::{self, Hv, check};
use crate::lock;
use crate::mem::{Bad, GuestMem};
use crate::state;
use std::fs::File;
use std::sync::{Mutex, MutexGuard};

/// The host's page size.
pub const PAGE: u64 = 16 << 10;

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_vm_page_range_query(task: u32, addr: u64, size: u64, out: u64, n: *mut u64) -> i32;
}
/// What `mach_vm_page_range_query` says of a page of this process's own: it was written to
/// (`VM_PAGE_QUERY_PAGE_DIRTY`), is out in the swap, or was copied from a file.
const OWN: i32 = 0x08 | 0x10 | 0x20;

/// Whether each page of `len` bytes at `at` was written to, by the guest or for it. `None`: macOS
/// doesn't say.
fn written(mem: &GuestMem, at: u64, len: u64) -> Result<Option<Vec<bool>>, Bad> {
    let p = mem.at(at, len)? as u64;
    let mut all = Vec::with_capacity((len / PAGE) as usize);
    let mut found = [0i32; 1024];
    while (all.len() as u64) < len / PAGE {
        let done = all.len() as u64;
        let mut n = (len / PAGE - done).min(found.len() as u64);
        // SAFETY: this process's own mapping, and room for as many answers as pages asked for.
        let r = unsafe {
            mach_vm_page_range_query(
                mach_task_self_,
                p + done * PAGE,
                n * PAGE,
                found.as_mut_ptr() as u64,
                &raw mut n,
            )
        };
        if r != 0 || n == 0 {
            return Ok(None);
        }
        all.extend(found[..n as usize].iter().map(|f| f & OWN != 0));
    }
    Ok(Some(all))
}

/// Why pages weren't taken back.
#[derive(Debug)]
pub enum Failed {
    /// Nothing happened to them.
    Kept(Bad),
    /// The guest's memory has a hole now: it can't go on.
    Lost(String),
}

impl From<Bad> for Failed {
    fn from(e: Bad) -> Failed {
        Failed::Kept(e)
    }
}

/// What is known of the pages.
#[derive(Debug, Default)]
struct Known {
    /// Whether zeroes lie under each; found out when it is first needed.
    zero: Option<Vec<bool>>,
    /// How often some were replaced.
    replaced: u64,
}

/// The guest's pages, whoever they belong to.
#[derive(Debug)]
pub struct Pages {
    /// The snapshot's memory, if the VM started from one.
    snapshot: Option<File>,
    /// Locked for as long as the guest has no memory where pages are being replaced.
    known: Mutex<Known>,
}

impl Pages {
    pub fn new(snapshot: Option<File>) -> Pages {
        Pages {
            snapshot,
            known: Mutex::default(),
        }
    }

    /// Whether zeroes lie under each page of `mem`.
    fn zero<'a>(&self, k: &'a mut MutexGuard<'_, Known>, mem: &GuestMem) -> &'a mut [bool] {
        let n = (mem.len() / PAGE) as usize;
        k.zero.get_or_insert_with(|| match &self.snapshot {
            None => vec![true; n],
            // One that doesn't say may have something anywhere.
            Some(f) => state::holes(f, PAGE)
                .ok()
                .filter(|h| h.len() == n)
                .unwrap_or_else(|| vec![false; n]),
        })
    }

    /// Which pages of the guest's memory hold only zeroes, as far as can be told without looking.
    pub fn blank(&self, mem: &GuestMem) -> Result<Vec<bool>, Bad> {
        let own = written(mem, mem.start(), mem.len())?;
        let mut k = lock(&self.known);
        let zero = self.zero(&mut k, mem);
        Ok(match own {
            None => vec![false; zero.len()],
            Some(own) => own.iter().zip(zero).map(|(own, zero)| !own && *zero).collect(),
        })
    }

    /// Takes back the memory of `len` bytes at `addr`, which the guest doesn't use: from here on they
    /// are zeroes. Pages that take none are left alone.
    pub fn free(&self, hv: &Hv, mem: &GuestMem, addr: u64, len: u64) -> Result<(), Failed> {
        let Some((at, len)) = whole_pages(mem, addr, len, PAGE)? else {
            return Ok(());
        };
        let from = ((at - mem.start()) / PAGE) as usize;
        let these = from..from + (len / PAGE) as usize;
        let mut k = lock(&self.known);
        if self.zero(&mut k, mem)[these.clone()].iter().all(|z| *z)
            && written(mem, at, len)?.is_some_and(|w| !w.contains(&true))
        {
            return Ok(());
        }
        let p = mem.at(at, len)?;
        let n = len as usize;
        // SAFETY: whole pages of the guest's memory, which stay this process's all along.
        check(unsafe { (hv.hv_vm_unmap)(at, n) }, "take back free memory").map_err(Bad)?;
        k.replaced += 1;
        // SAFETY: the same pages, now without the guest, are replaced by fresh ones in place.
        let back = unsafe {
            let fresh = libc::mmap(
                p.cast(),
                n,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            );
            if fresh == libc::MAP_FAILED {
                Err(format!("map fresh memory: {}", std::io::Error::last_os_error()))
            } else {
                check((hv.hv_vm_map)(p.cast(), at, n, hv::ALL), "give it fresh memory")
            }
        };
        back.map_err(Failed::Lost)?;
        self.zero(&mut k, mem)[these].fill(true);
        Ok(())
    }

    /// How often pages were replaced, once none are being.
    pub fn replaced(&self) -> u64 {
        lock(&self.known).replaced
    }
}
