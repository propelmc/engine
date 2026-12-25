//! Where a VM's memory and state are dumped before a snapshot is made of them ([`Staged`]), and the
//! admission of a build's and a hibernate's dump ([`admit`]; a checkpoint's has plans of its own,
//! [`crate::checkpoint::admit`]).
//!
//! In RAM (tmpfs) a dump takes as much again as the guest's memory for the seconds it exists. On
//! the store's disk it takes none: its page cache is the kernel's to write back and drop, and where
//! little is left the dump is slowed down to that ([`crate::room::dump_may_take`]). RAM is much
//! faster, so it is tried first, idle hot tiers evicted for it; short of it even so, the disk is used
//! rather than the request refused. A 2 GiB build then needs its VM's RAM and no second copy of it.

use crate::fsx::RemoveOnDrop;
use crate::instance::{RamUse, VMSTATE_ROOM};
use crate::manifest::{FileDigest, HotKind};
use crate::snapshots::hot::{DiskDump, Dump};
use crate::store::Store;
use crate::vm::{SnapshotFiles, StagingDir};
use crate::{PropelError, Result};
use propel_proto::ErrorCode;
use std::path::{Path, PathBuf};

/// The snapshot's stat that says where its memory was staged ([`Dump::place`]).
pub const STAT: &str = "staging";
/// What a request staged on disk tells its client.
pub const ON_DISK: &str = "short of RAM: staging the memory on disk";

/// The directory a VM's memory and state go to. Dropped, it goes, with what is in it.
#[derive(Debug)]
pub struct Staged {
    dir: StagingDir,
    /// The memory's file, on the store's disk.
    disk: Option<DiskDump>,
    _gone: RemoveOnDrop,
}

impl Staged {
    fn new(dir: StagingDir) -> Result<Staged> {
        std::fs::create_dir_all(dir.path()).map_err(|e| PropelError::io("create", dir.path(), e))?;
        Ok(Staged {
            _gone: RemoveOnDrop::new(dir.path()),
            dir,
            disk: None,
        })
    }

    /// Beside hot tiers of `kind`, at `dir` ([`Store::mem_staging`]): in RAM, but where those are
    /// on disk. Its room is the caller's to admit.
    pub fn beside_hot(kind: &HotKind, dir: PathBuf) -> Result<Staged> {
        Staged::new(StagingDir::beside(kind, dir))
    }

    /// [`Staged::beside_hot`], the memory's file allocated by `stage` ([`HotEnv::stage`]): a full
    /// filesystem refuses here, never mid-dump. Returned with it, what of `room` (held for that
    /// file) must stay held: nothing once it is allocated, since it holds its RAM itself then
    /// (shmem, gone from `MemAvailable`) and counting both would refuse others what is free.
    ///
    /// [`HotEnv::stage`]: crate::snapshots::hot::HotEnv::stage
    pub fn allocated_beside_hot<R>(
        kind: &HotKind,
        dir: PathBuf,
        room: Option<R>,
        stage: impl FnOnce(&StagingDir) -> Result<bool>,
    ) -> Result<(Staged, Option<R>)> {
        let staged = Staged::beside_hot(kind, dir)?;
        let allocated = stage(&staged.dir)?;
        Ok((staged, room.filter(|_| !allocated)))
    }

    /// On the store's disk for want of RAM, `mem` bytes allocated for the memory
    /// ([`DiskDump::allocate`]): `capacity_exhausted` without the space.
    pub fn on_disk(store: &Store, op: &str, mem: u64) -> Result<Staged> {
        let mut s = Staged::new(StagingDir::on_disk(store.disk_dump_staging(op)))?;
        s.disk = Some(DiskDump::allocate(&s.dir.mem(), mem)?);
        Ok(s)
    }

    pub fn dir(&self) -> &StagingDir {
        &self.dir
    }

    /// Whether it is on disk for want of RAM ([`Staged::on_disk`]).
    pub fn for_want_of_ram(&self) -> bool {
        self.disk.is_some()
    }

    /// The memory dumped here, as `files` reports it.
    pub fn dump<'a>(&'a self, files: &'a SnapshotFiles) -> Dump<'a> {
        match &self.disk {
            Some(d) => Dump::Disk(d),
            None => Dump::InPlace {
                path: &files.mem,
                on_disk: self.dir.is_on_disk(),
            },
        }
    }
}

/// Moves staged file `from` to `to`: renamed on one filesystem, else copied (its staging removes
/// it). Its digest; the caller syncs it ([`crate::snapshots::commit`]).
pub fn keep(from: &Path, to: &Path) -> Result<FileDigest> {
    if std::fs::rename(from, to).is_err() {
        std::fs::copy(from, to).map_err(|e| PropelError::io("copy", from, e))?;
    }
    FileDigest::of(to)
}

/// Whether a build's dump, which becomes a hot tier of `kind`, may be staged on disk. On hugetlbfs that
/// saves the copy in RAM. On tmpfs the copy in RAM is the hot tier, renamed: there the disk only spares
/// the host both the VM's memory and the copy at once, which is done where servers map that file
/// (`mapped`, [`crate::snapshots::hot::mapped`]): a host too small for both then builds as it does on
/// hugetlbfs.
pub fn disk_for(kind: &HotKind, mapped: bool) -> bool {
    match kind {
        HotKind::Hugetlbfs => true,
        HotKind::Tmpfs => mapped,
        _ => false,
    }
}

/// What is dumped, and so what it needs. `mem` is the guest's memory throughout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpOf {
    /// A build's snapshot VM, admitted with its dump. `disk`: its dump may go there ([`disk_for`]).
    Build { disk: bool },
    /// A hibernating instance, whose VM runs already. `disk`: its dump may go there; not where the
    /// other place is on that disk too (macOS).
    Hibernate { disk: bool },
}

impl DumpOf {
    /// The VM's RAM, if it is admitted here: its memory and [`VMSTATE_ROOM`].
    fn vm(self, mem: u64) -> Option<u64> {
        matches!(self, DumpOf::Build { .. }).then_some(mem + VMSTATE_ROOM)
    }

    /// The RAM of a dump staged there. A build's vmstate is in its VM's room.
    fn copy(self, mem: u64) -> u64 {
        match self {
            DumpOf::Build { .. } => mem,
            DumpOf::Hibernate { .. } => crate::instance::dump_bytes(mem),
        }
    }

    /// The space a dump staged on disk needs there. A hibernate's disk tier is written beside it,
    /// after the pause, and may be as large.
    fn disk(self, mem: u64) -> Option<u64> {
        match self {
            DumpOf::Build { disk } => disk.then_some(mem),
            DumpOf::Hibernate { disk } => disk.then_some(2 * mem),
        }
    }

    fn what(self) -> RamUse {
        match self {
            DumpOf::Build { .. } => RamUse::Build,
            DumpOf::Hibernate { .. } => RamUse::HibernateStaging,
        }
    }
}

/// The host a dump is admitted on: the daemon's (or a direct build's), or the host model's.
pub trait DumpHost {
    /// RAM held until it is dropped.
    type Room;
    type Staged;
    /// Holds `parts` bytes of RAM for `what`, all or none, idle hot tiers evicted for them.
    fn room(&mut self, parts: &[u64], what: RamUse) -> Result<Vec<Self::Room>>;
    /// A staging place in RAM, `copy` held for it; what of `copy` must stay held.
    fn in_ram(&mut self, copy: Option<Self::Room>) -> Result<(Self::Staged, Option<Self::Room>)>;
    /// Refuses unless the store's disk has `need` bytes to spare. Takes nothing.
    fn disk_space(&mut self, need: u64) -> Result<()>;
    /// A staging place on the store's disk, its space taken.
    fn on_disk(&mut self) -> Result<Self::Staged>;
}

/// A dump admitted ([`admit`]).
#[derive(Debug)]
pub struct Admitted<R, S> {
    /// The VM's RAM, if it was admitted too.
    pub vm: Option<R>,
    /// RAM of the dump's that isn't taken yet.
    pub copy: Option<R>,
    pub staged: S,
}

/// Admits the dump of `mem` bytes `of` makes, its VM's RAM with it: staged in RAM, or short of that
/// on the store's disk. Refused, the error is the shortfall of RAM whose end would let it in: the
/// VM's alone when the disk has the space, else the VM's and the dump's, and why not the disk.
pub fn admit<H: DumpHost>(host: &mut H, of: DumpOf, mem: u64) -> Result<Admitted<H::Room, H::Staged>> {
    let vm = of.vm(mem);
    let parts: Vec<u64> = vm.into_iter().chain([of.copy(mem)]).collect();
    let in_ram = host.room(&parts, of.what()).and_then(|rooms| {
        let mut rooms = rooms.into_iter();
        let vm = vm.and_then(|_| rooms.next());
        let (staged, copy) = host.in_ram(rooms.next())?;
        Ok(Admitted { vm, copy, staged })
    });
    let short = match in_ram {
        Err(e) if e.code() == ErrorCode::CapacityExhausted => e,
        other => return other,
    };
    let Some(space) = of.disk(mem) else {
        return Err(short);
    };
    // Asked before anything more is evicted for the VM alone.
    if let Err(e) = host.disk_space(space) {
        return Err(not_on_disk(short, e));
    }
    let vm = match vm {
        Some(vm) => host.room(&[vm], of.what())?.pop(),
        None => None,
    };
    match host.on_disk() {
        Ok(staged) => Ok(Admitted {
            vm,
            copy: None,
            staged,
        }),
        Err(e) => Err(not_on_disk(short, e)),
    }
}

/// Refusal `short` of a dump in RAM, when `disk` is why it didn't go to the disk either.
fn not_on_disk(short: PropelError, disk: PropelError) -> PropelError {
    if disk.code() != ErrorCode::CapacityExhausted {
        return disk;
    }
    short.noting(format_args!(
        "nor can the memory be staged on disk: {}",
        disk.shortage()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const MEM: u64 = 2048 * MIB;
    const BUILD: DumpOf = DumpOf::Build { disk: true };

    fn short(resource: &str, need: u64, available: u64) -> PropelError {
        PropelError::CapacityExhausted {
            unit: "MiB".into(),
            resource: resource.into(),
            need: need / MIB,
            available: available / MIB,
            retry_after_s: 5,
        }
    }

    /// `ram` and `disk` MiB to admit against; `tmpfs`: a file in RAM can be allocated.
    struct Fake {
        ram: u64,
        tmpfs: bool,
        disk: u64,
        asked: Vec<u64>,
    }

    impl DumpHost for Fake {
        type Room = u64;
        type Staged = &'static str;
        fn room(&mut self, parts: &[u64], what: RamUse) -> Result<Vec<u64>> {
            let need: u64 = parts.iter().sum();
            self.asked.push(need / MIB);
            if need > self.ram * MIB {
                return Err(short(what.resource(), need, self.ram * MIB));
            }
            Ok(parts.iter().map(|p| p / MIB).collect())
        }
        fn in_ram(&mut self, copy: Option<u64>) -> Result<(&'static str, Option<u64>)> {
            if !self.tmpfs {
                return Err(short("the tmpfs", MEM, 0));
            }
            Ok(("ram", copy))
        }
        fn disk_space(&mut self, need: u64) -> Result<()> {
            if need > self.disk * MIB {
                return Err(short("the disk", need, self.disk * MIB));
            }
            Ok(())
        }
        fn on_disk(&mut self) -> Result<&'static str> {
            Ok("disk")
        }
    }

    fn host(ram: u64, disk: u64) -> Fake {
        Fake {
            ram,
            tmpfs: true,
            disk,
            asked: vec![],
        }
    }

    #[test]
    fn ram_comes_first_and_the_disk_when_it_is_short() {
        let mut h = host(4112, 4096);
        let a = admit(&mut h, BUILD, MEM).unwrap();
        assert_eq!((a.vm, a.copy, a.staged), (Some(2064), Some(2048), "ram"));
        assert_eq!(h.asked, [4112], "with room in RAM nothing else is tried");
        // Short of the copy's: the VM's alone is held.
        let a = admit(&mut host(4111, 2048), BUILD, MEM).unwrap();
        assert_eq!((a.vm, a.copy, a.staged), (Some(2064), None, "disk"));
        // A hibernate's VM runs already: on disk it asks for no RAM at all, but for the space of its
        // disk tier too.
        let mut h = host(2063, 4096);
        let a = admit(&mut h, DumpOf::Hibernate { disk: true }, MEM).unwrap();
        assert_eq!((a.vm, a.copy, a.staged), (None, None, "disk"));
        assert_eq!(h.asked, [2064]);
        assert!(admit(&mut host(2063, 4095), DumpOf::Hibernate { disk: true }, MEM).is_err());
        // A tmpfs too full for the dump, whatever RAM there is.
        let mut h = host(8192, 4096);
        h.tmpfs = false;
        assert_eq!(
            admit(&mut h, DumpOf::Hibernate { disk: true }, MEM)
                .unwrap()
                .staged,
            "disk"
        );
    }

    #[test]
    fn a_refusal_names_the_shortfall_that_would_let_it_in() {
        // Short even on disk: what is left to wait for is the VM's room.
        let e = admit(&mut host(1000, 4096), BUILD, MEM).unwrap_err();
        assert!(
            matches!(e, PropelError::CapacityExhausted { need: 2064, .. }),
            "{e}"
        );
        // The disk full: the RAM for both, and why not the disk; nothing evicted for the VM alone.
        let mut h = host(3000, 100);
        let e = admit(&mut h, BUILD, MEM).unwrap_err();
        assert_eq!(h.asked, [4112]);
        let PropelError::CapacityExhausted { resource, need, .. } = &e else {
            panic!("{e}");
        };
        assert_eq!(*need, 4112);
        assert!(
            resource.starts_with("build RAM (nor can the memory be staged on disk: "),
            "{resource}"
        );
        // A dump that can't go there is refused as it always was.
        let e = admit(&mut host(3000, 4096), DumpOf::Build { disk: false }, MEM).unwrap_err();
        assert_eq!(
            e.to_string(),
            short("build RAM", 4112 * MIB, 3000 * MIB).to_string()
        );
    }

    #[test]
    fn a_staging_is_allocated_and_gone_once_dropped() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        let s = Staged::on_disk(&store, "op", 4 * MIB).unwrap();
        assert!(s.dir().is_on_disk());
        let mem = s.dir().mem();
        assert_eq!(
            std::fs::metadata(&mem).unwrap().len(),
            crate::snapshots::hot::ahead_len(4 * MIB)
        );
        std::fs::write(s.dir().vmstate(), b"state").unwrap();
        let kept = d.path().join("vmstate");
        assert_eq!(keep(&s.dir().vmstate(), &kept).unwrap().bytes, 5);
        assert_eq!(std::fs::read(&kept).unwrap(), b"state");
        let dir = s.dir().path().to_owned();
        drop(s);
        assert!(!dir.exists() && kept.exists());
        // Refused, it leaves nothing. (Windows, where no daemon runs, can't say what is free: it
        // refuses the file's size instead.)
        let e = Staged::on_disk(&store, "big", 1 << 60).unwrap_err();
        if cfg!(unix) {
            assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}");
        }
        assert!(!store.disk_dump_staging("big").exists());

        // In RAM: its room goes once its file holds it, stays when it doesn't, and a full tmpfs
        // leaves nothing.
        let dir = store.shm_staging("op");
        let (_s, room) =
            Staged::allocated_beside_hot(&HotKind::Tmpfs, dir.clone(), Some(1), |_| Ok(true)).unwrap();
        assert_eq!(room, None);
        let (_s, room) = Staged::allocated_beside_hot(&HotKind::Tmpfs, dir, Some(1), |_| Ok(false)).unwrap();
        assert_eq!(room, Some(1));
        let full = store.shm_staging("full");
        let no = |_: &StagingDir| Err(short("the tmpfs", MEM, 0));
        Staged::allocated_beside_hot(&HotKind::Tmpfs, full.clone(), Some(1), no).unwrap_err();
        assert!(!full.exists());
    }
}
