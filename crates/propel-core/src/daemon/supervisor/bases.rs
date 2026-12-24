//! The thread that makes the bases of layered builds ([`crate::build::layered`]), when
//! [`crate::daemon::bases`] says so. Its VM and its own work give way to every other ([`crate::behind`]), and
//! what it needs is never made by evicting something, nor by writing its memory to a disk that is there for
//! want of RAM: without room there is no base.

use super::super::bases::Turn;
use super::super::keeper::{Limits, Memory};
use super::{Inner, guard};
use crate::build::layered::{Bases, CloneFrom, WantedBase};
use crate::snapshots::{self, hot::SystemHot};
use crate::vm::host::HostVms;
use crate::{PropelError, Result};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the bases are looked through for one too many after a new one, and how long that waits for
/// whoever uses the store.
const TIDY_TRIES: u32 = 10;
const TIDY_AGAIN: Duration = Duration::from_secs(1);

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
    /// that of its VM, beside which the dump of it is written.
    fn no_room(&self, mem: u64) -> Option<&'static str> {
        let is_short = |(limits, now): (Limits, Memory), takes| limits.short_by(now.without(takes)) > 0;
        if self.disk_room().is_some_and(|r| is_short(r, mem)) {
            return Some("the disk is nearly full");
        }
        let is_short = if self.cfg.backing.hot_kind().takes_ram() {
            let takes = 2 * mem + crate::instance::VMSTATE_ROOM;
            self.cache_room().is_some_and(|r| is_short(r, takes))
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
        while let Some(mut turn) = self.bases.next() {
            let without = turn.what.without.join(", ");
            if let Some(full) = self.no_room(u64::from(turn.what.recipe.vm.memory_mib) << 20) {
                if turn.no_room() {
                    crate::logln!("propel-engine serve: no base without {without} for now: {full}");
                }
                continue;
            }
            let t = Instant::now();
            let made = crate::boot::with_cancel(turn.work.cancel.clone(), || self.make_base(&turn));
            let gave_way = turn.work.is_ended();
            if matches!(made, Ok(Some(_))) {
                turn.made();
            }
            drop(turn);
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
        let made = self
            .builder(&http, &hv, &env, None)
            .make_base(want, &mut |_, _| ())?;
        let Some(m) = made else {
            return Ok(None);
        };
        if self.clones() == Some(CloneFrom::Chunks) {
            // Only its disk tier is of use.
            let used = snapshots::last_used(&self.cfg.store, &m);
            guard(&self.unwanted).insert(m.id.clone(), used);
            self.disk
                .rush(std::slice::from_ref(&m.id), Duration::from_secs(600));
        } else {
            self.disk.start(&m.id);
        }
        Ok(Some(m.id))
    }

    /// The free space on the store's disk, and how much of it is to stay free.
    fn disk_room(&self) -> Option<(Limits, Memory)> {
        super::cache_room(&crate::manifest::HotKind::Disk, &self.cfg.store)
    }

    /// Whether the store's disk is nearly full.
    pub(super) fn disk_is_short(&self) -> bool {
        self.disk_room().is_some_and(|(l, now)| l.short_by(now) > 0)
    }

    /// Removes the bases that the last one is one too many for. Tried for some seconds while others use the
    /// store: later the store's own prune does it.
    fn drop_surplus_bases(&self) {
        let (store, now) = (&self.cfg.store, jiff::Timestamp::now());
        for _ in 0..TIDY_TRIES {
            let gone = {
                let _tending = guard(&self.tending);
                let alone = store.lock_exclusive();
                alone.and_then(|_alone| {
                    snapshots::drop_surplus_bases(store, Some(&self.cfg.host), now, &self.lingering_env())
                })
            };
            match gone {
                Ok(gone) => {
                    if !gone.is_empty() {
                        crate::logln!("propel-engine serve: removed the base(s) {}", gone.join(", "));
                        self.gate.released();
                    }
                    return;
                }
                Err(PropelError::InUse { .. }) => {}
                Err(e) => {
                    crate::logln!("propel-engine serve: bases stay that no build is likely to use: {e}");
                    return;
                }
            }
            if self.keeper_stop.sleep(TIDY_AGAIN) {
                return;
            }
        }
    }
}
