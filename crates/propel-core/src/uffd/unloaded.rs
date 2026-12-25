//! What a dumped guest never had of its memory ([`Unloaded`]).
//!
//! A dump reads the guest's whole memory, also what it never asked for since its restore. All of that would
//! be loaded for it: hundreds of MiB, just when a host that is short of memory saves a server to get some
//! back, and promised to nobody. But the VM ends with its dump, and those blocks are in the snapshot it was
//! restored from as they always were. So the dump is given the kernel's zero page for them, which takes
//! nothing ([`super::linux::UffdServer::dumping`]), and once the VM and its memory are gone they are copied
//! from there into the file.

use super::HUGE;
use crate::pagesource::PageSource;
use crate::{PropelError, Result};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// The blocks of a guest's memory that its dump has as zeros, and where their contents are.
#[derive(Debug)]
pub struct Unloaded {
    source: Arc<dyn PageSource>,
    /// Offsets and lengths in the memory's file.
    blocks: Vec<(u64, u64)>,
}

impl Unloaded {
    pub fn new(source: Arc<dyn PageSource>, blocks: Vec<(u64, u64)>) -> Unloaded {
        Unloaded { source, blocks }
    }

    pub fn bytes(&self) -> u64 {
        self.blocks.iter().map(|b| b.1).sum()
    }

    /// The blocks, joined where they touch and cut at every 2 MiB: a chunked source's pages.
    fn pieces(&self) -> Vec<(u64, usize)> {
        let mut blocks = self.blocks.clone();
        blocks.sort_unstable();
        let mut joined: Vec<(u64, u64)> = Vec::new();
        for (off, len) in blocks {
            match joined.last_mut() {
                Some((o, l)) if *o + *l == off => *l += len,
                _ => joined.push((off, len)),
            }
        }
        let mut pieces = Vec::new();
        for (mut off, len) in joined {
            let end = off + len;
            while off < end {
                let next = ((off / HUGE + 1) * HUGE).min(end);
                pieces.push((off, (next - off) as usize));
                off = next;
            }
        }
        pieces
    }

    /// Copies them into the dump at `mem`, which has zeros there; on several threads, as many as the source
    /// has helpers for a restore and one. Gives up once `stopped`.
    pub fn copy_into(&self, mem: &Path, stopped: &(dyn Fn() -> bool + Sync)) -> Result<()> {
        let pieces = self.pieces();
        if pieces.is_empty() {
            return Ok(());
        }
        let file = File::options()
            .write(true)
            .open(mem)
            .map_err(|e| PropelError::io("open", mem, e))?;
        let (next, over) = (AtomicUsize::new(0), AtomicBool::new(false));
        let failed: Mutex<Option<PropelError>> = Mutex::new(None);
        let wanted = || !over.load(Ordering::Relaxed) && !stopped();
        let copy = || -> Result<()> {
            let mut buf = Vec::new();
            while let Some(&(off, len)) = pieces.get(next.fetch_add(1, Ordering::Relaxed)) {
                let gave_up = || PropelError::Internal("the daemon stops during the dump".into());
                if !wanted() {
                    return Err(gave_up());
                }
                let data = match self.source.mapped(off, len) {
                    Some(d) => d,
                    None => {
                        buf.resize(len.max(buf.len()), 0);
                        if !self.source.read_while(off, &mut buf[..len], false, &wanted)? {
                            return Err(gave_up());
                        }
                        &buf[..len]
                    }
                };
                if !crate::chunks::is_zero(data) {
                    file.write_all_at(data, off)
                        .map_err(|e| PropelError::io("write", mem, e))?;
                }
            }
            Ok(())
        };
        std::thread::scope(|s| {
            for _ in 0..(self.source.helpers() + 1).min(pieces.len()) {
                s.spawn(|| {
                    if let Err(e) = copy() {
                        over.store(true, Ordering::Relaxed);
                        // The others give up because of the first.
                        let mut failed = failed.lock().unwrap_or_else(PoisonError::into_inner);
                        failed.get_or_insert(e);
                    }
                });
            }
        });
        failed
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pagesource::ChunkSource;
    use std::io::Write;

    const CHUNK: usize = 2 << 20;

    /// An image of 3½ chunks, the second all zero, and its chunked source.
    fn image() -> (Vec<u8>, Arc<dyn PageSource>) {
        let img: Vec<u8> = (0..3 * CHUNK + CHUNK / 2)
            .map(|i| if i / CHUNK == 1 { 0 } else { (i % 251) as u8 + 1 })
            .collect();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&img[..], CHUNK as u64, &mut out).unwrap();
        (img, Arc::new(ChunkSource::new(index, out).unwrap()))
    }

    #[test]
    fn what_the_guest_never_had_is_copied_into_its_dump() {
        let (img, source) = image();
        let block = 64 << 10;
        // The first chunk's second half, in two blocks, the second chunk, and the rest from the third on.
        let lent = [
            (CHUNK - block, block),
            (CHUNK / 2, CHUNK / 2 - block),
            (CHUNK, CHUNK),
            (2 * CHUNK, CHUNK),
            (3 * CHUNK, CHUNK / 2),
        ];
        let blocks = lent.map(|(o, l)| (o as u64, l as u64)).to_vec();
        let u = Unloaded::new(source, blocks);
        assert_eq!(u.bytes(), 3 * CHUNK as u64);
        let cut: Vec<_> = u.pieces().iter().map(|p| (p.0 as usize, p.1)).collect();
        let whole = [
            (CHUNK / 2, CHUNK / 2),
            (CHUNK, CHUNK),
            (2 * CHUNK, CHUNK),
            (3 * CHUNK, CHUNK / 2),
        ];
        assert_eq!(cut, whole);

        // What the guest had, it changed.
        let mut dump = vec![0; img.len()];
        dump[..CHUNK / 2].fill(0xAB);
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(&dump).unwrap();
        u.copy_into(f.path(), &|| false).unwrap();
        dump[CHUNK / 2..].copy_from_slice(&img[CHUNK / 2..]);
        assert!(std::fs::read(f.path()).unwrap() == dump);
    }

    #[test]
    fn a_dump_without_them_is_no_dump() {
        let (_, source) = image();
        let f = tempfile::NamedTempFile::new().unwrap();
        let of = |off, len| Unloaded::new(source.clone(), vec![(off, len)]);
        of(0, 0).copy_into(Path::new("/nonexistent"), &|| true).unwrap();
        let e = of(0, HUGE).copy_into(f.path(), &|| true).unwrap_err();
        assert!(e.to_string().contains("stops"), "{e}");
        // Beyond the image: what the source says.
        let e = of(8 * HUGE, HUGE).copy_into(f.path(), &|| false).unwrap_err();
        assert!(e.to_string().contains("beyond"), "{e}");
        let e = of(0, HUGE)
            .copy_into(Path::new("/nonexistent"), &|| false)
            .unwrap_err();
        assert!(e.to_string().contains("nonexistent"), "{e}");
    }
}
