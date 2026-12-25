//! The thread that makes the bases of layered builds ([`crate::build::layered`]), when
//! [`crate::daemon::bases`] says so. Its VM and its own work give way to every other ([`crate::behind`]), and
//! what it needs is never made by evicting something, nor by writing its memory to a disk that is there for
//! want of RAM: without room there is no base.

use super::super::bases::Turn;
use super::super::keeper::{Limits, Memory, Resource};
use super::{Inner, guard};
use crate::Result;
use crate::build::Builder;
use crate::build::layered::{Bases, CloneFrom, WantedBase};
use crate::snapshots::{self, hot::SystemHot};
use crate::vm::host::HostVms;
use std::sync::Arc;
use std::time::Instant;

/// The RAM that a base takes whose VM has `mem` bytes: beside that the dump of it is written.
fn in_ram(mem: u64) -> u64 {
    2 * mem + crate::instance::VMSTATE_ROOM
}

/// Whether what is left with `takes` more taken isn't plenty. In the RAM that goes with what others are promised
/// ([`crate::instance::outstanding`]): else the base would be refused its room after all, and not be wanted any more.
fn is_short((limits, now): (Limits, Memory), takes: u64) -> bool {
    limits.short_by(now.without(takes)) > 0
}

impl Bases for Inner {
    fn make_way(&self, fits: &dyn Fn(&WantedBase) -> bool, waits: &mut dyn FnMut()) -> bool {
        // While somebody waits for the base, nor does its memory's compression give way.
        let mut hurry = None;
        self.bases.make_way(fits, &mut || {
            waits();
            hurry = Some(self.disk.hurry());
        })
    }

    /// Unless plenty of room is left with what a base takes: on the disk for its memory, and in the RAM for
    /// that of its VM.
    fn no_room(&self, mem: u64) -> Option<&'static str> {
        if self.disk_room().is_some_and(|r| is_short(r, mem)) {
            return Some("the disk is nearly full");
        }
        let is_short = if self.cfg.backing.hot_kind().takes_ram() {
            let (_, promised) = crate::instance::host::outstanding_here(&self.cfg.store.instances(), &[]);
            self.cache_room()
                .is_some_and(|r| is_short(r, in_ram(mem) + promised))
        } else {
            crate::macos::is_short_of_memory()
        };
        is_short.then_some("the host is short of memory")
    }
}

impl Inner {
    /// What a build restores a base from here. `None`: this host's builds are whole.
    pub(super) fn clones(&self) -> Option<CloneFrom> {
        if self.cfg.gvisor.is_some() {
            None
        } else if !self.cfg.backing.hot_kind().takes_ram() {
            Some(CloneFrom::Hot)
        } else {
            self.cfg.uffd.then_some(CloneFrom::Chunks)
        }
    }

    pub(super) fn start_base_maker(self: &Arc<Self>) {
        if self.clones().is_none() {
            return;
        }
        let me = self.clone();
        let made = std::thread::Builder::new()
            .name("bases".into())
            .spawn(move || me.make_bases());
        match made {
            Ok(h) => *guard(&self.base_maker) = Some(h),
            Err(e) => crate::logln!("propel-engine serve: no bases, so every build is whole ({e})"),
        }
    }

    /// Until the shutdown.
    fn make_bases(&self) {
        while let Some(turn) = self.bases.next() {
            let without = turn.what.without.join(", ");
            if let Some(full) = self.no_room(u64::from(turn.what.recipe.vm.memory_mib) << 20) {
                if turn.no_room() {
                    crate::logln!("propel-engine serve: no base without {without} for now: {full}");
                }
                continue;
            }
            let t = Instant::now();
            let made = crate::boot::with_cancel(turn.work.cancel.clone(), || self.make_base(&turn));
            let work = turn.work.clone();
            let gave_way = work.is_ended();
            turn.over(matches!(made, Ok(Some(_))), || self.gate.released());
            match made {
                Ok(None) => {}
                Ok(Some(id)) => {
                    crate::logln!(
                        "propel-engine serve: {id}: a base without {without} for the next builds ({:.1} s)",
                        t.elapsed().as_secs_f64()
                    );
                    self.drop_surplus_bases();
                }
                Err(_) if gave_way => {
                    crate::logln!("propel-engine serve: the base without {without} gave way");
                }
                Err(e) => crate::logln!(
                    "propel-engine serve: no base without {without}: {}",
                    e.bare_message()
                ),
            }
        }
    }

    /// Makes the base whose turn it is.
    fn make_base(&self, turn: &Turn<'_, WantedBase>) -> Result<Option<String>> {
        let want = &*turn.what;
        let http = crate::assets::download::Http::new(self.cfg.transport.clone());
        let hv = HostVms {
            behind: Some(turn.work.clone()),
            ..self.hypervisor()
        };
        let env = SystemHot {
            evict: false,
            ..self.hot_env()
        };
        let builder = Builder {
            compress: &|mem, out, cancel| self.disk.compress(mem, out, cancel),
            ..self.builder(&http, &hv, &env, None)
        };
        let made = builder.make_base(want, &mut |_, _| ());
        Ok(made.map_err(|e| hv.noted.explain(e))?.map(|m| m.id))
    }

    /// The free space on the store's disk, and how much of it is to stay free.
    fn disk_room(&self) -> Option<(Limits, Memory)> {
        super::cache_room(&crate::manifest::HotKind::Disk, &self.cfg.store)
    }

    /// Whether the store's disk is nearly full.
    pub(super) fn disk_is_short(&self) -> bool {
        self.disk_room().is_some_and(|(l, now)| l.short_by(now) > 0)
    }

    /// Removes bases for as long as the disk is nearly full, whatever the memory keeper has to do.
    pub(super) fn keep_disk_from_bases(&self) {
        while self.disk_is_short() && self.tends(|| self.drop_a_base(Some(Resource::Disk))) == Some(true) {}
    }

    /// `attempt`, for which bases go if the disk is short of the space it takes
    /// ([`snapshots::with_space_of_bases`]). The caller holds the store.
    pub(super) fn with_space_of_bases<T>(&self, attempt: impl FnMut() -> Result<T>) -> Result<T> {
        snapshots::with_space_of_bases(&self.cfg.store, &self.hot_env(), attempt)
    }

    /// Removes the bases that the last one is one too many for. Later the store's own prune does it.
    fn drop_surplus_bases(&self) {
        let _tending = guard(&self.tending);
        match self.cfg.store.lock_shared() {
            Ok(_store) => while self.drop_a_base(None) {},
            Err(e) => crate::logln!("propel-engine serve: bases stay that no build is likely to use: {e}"),
        }
    }

    /// Whether a base went ([`snapshots::drop_a_base`]). The caller holds the store.
    pub(super) fn drop_a_base(&self, short_of: Option<Resource>) -> bool {
        let (store, host) = (&self.cfg.store, Some(&self.cfg.host));
        let now = jiff::Timestamp::now();
        let gone = snapshots::drop_a_base(store, &[], host, now, short_of, &self.lingering_env());
        if gone.is_some() {
            self.gate.released();
        }
        gone.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::{RamUse, ram_admits};

    #[test]
    fn a_base_that_is_begun_gets_its_room_whatever_the_servers_are_promised() {
        const GIB: u64 = 1 << 30;
        let mem = 2 * GIB;
        let (mut begun, mut waits) = (0, 0);
        for total in [8, 16, 64] {
            for (available, promised) in (0..=total).flat_map(|a| (0..=a).map(move |p| (a * GIB, p * GIB))) {
                let now = Memory {
                    available,
                    stalled: 0.0,
                };
                if is_short((Limits::of(total * GIB), now), in_ram(mem) + promised) {
                    waits += 1;
                    continue;
                }
                begun += 1;
                ram_admits(available, promised, in_ram(mem), RamUse::Build).unwrap();
            }
        }
        assert!(begun > 0 && waits > 0);
        // Where servers count whole, much of the memory is there and not to be had.
        let now = Memory {
            available: 32 * GIB,
            stalled: 0.0,
        };
        assert!(!is_short((Limits::of(64 * GIB), now), in_ram(mem)));
        assert!(is_short((Limits::of(64 * GIB), now), in_ram(mem) + 25 * GIB));
    }
}
