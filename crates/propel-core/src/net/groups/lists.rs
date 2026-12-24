//! A group's links on macOS, where a VM's own program is its network: each proxy's program has the list
//! of the backends its guest may reach and connects to them itself (`propel_vmhost`'s `net`). There
//! are no rules, no routes, and nothing in between.
//!
//! - **A backend is named by its instance**, not by an address of the Mac: its program finds that VM's own
//!   socket by it. An instance's id is never used again, so a list that is out of date leads to a VM that
//!   is gone, or that is what it says, and never to something else that listens on this machine.
//! - **A list is right before its guest runs** ([`Groups::starting`]), and changes while it does. What
//!   changed while its program was starting it hears of as soon as that is up ([`Groups::started`]).
//! - **Whoever changes the groups waits until every proxy concerned has said that it goes by the new
//!   list**, its connections to others cut; not with the registry locked, so that nobody else waits for a
//!   program that takes its time. Each proxy is told by one thread at a time, of the groups as they are
//!   by then, so that an older list never comes after a newer one.
//! - **A program that doesn't answer is ended**, and its server with it: nobody could take a link from
//!   it any more.
//! - A backend's program isn't told anything, nor is one of a server outside any group.

use super::{Groups, State, Ways};
use crate::Result;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, PoisonError};

/// The game port of `instance`, as a proxy's guest finds it: at its `service` address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backend {
    pub service: Ipv4Addr,
    pub instance: String,
}

/// The program of a VM that is its guest's network too.
pub trait Program: Send + Sync + std::fmt::Debug {
    /// Lets its guest reach `backends` and nobody else. On return that is so, and its connections to
    /// others are over; as they are when the program has ended.
    fn reach(&self, backends: &[Backend]) -> Result<()>;
    /// Ends it, and returns once it is gone.
    fn end(&self);
}

#[derive(Debug)]
pub(super) struct Running {
    instance: String,
    program: Arc<dyn Program>,
    /// The list it goes by. Locked while it is told another.
    told: Mutex<Vec<Backend>>,
}

/// The programs that run, by slot, each with the list that it goes by or that somebody is about to tell it.
#[derive(Debug, Default)]
pub struct Lists {
    running: BTreeMap<u16, (Arc<Running>, Vec<Backend>)>,
}

impl Lists {
    pub(super) fn forget(&mut self, n: u16) {
        self.running.remove(&n);
    }
}

impl State {
    /// The backends that instance `id` reaches as a proxy: those that are ready, by service address.
    pub(super) fn backends_of(&self, id: &str) -> Vec<Backend> {
        self.ready_backends(id)
            .map(|(service, instance, _)| Backend {
                service,
                instance: instance.to_owned(),
            })
            .collect()
    }

    /// The programs that the last change concerns, as their list is another now: whoever made it tells
    /// them.
    pub(super) fn concerned(&mut self) -> Vec<Arc<Running>> {
        let Ways::Lists(l) = &self.ways else { return vec![] };
        let new = l.running.values().map(|(r, _)| self.backends_of(&r.instance));
        let new: Vec<_> = new.collect();
        let Ways::Lists(l) = &mut self.ways else {
            return vec![];
        };
        let all = l.running.values_mut().zip(new);
        all.filter(|((_, old), new)| old != new)
            .map(|((r, old), new)| {
                *old = new;
                r.clone()
            })
            .collect()
    }
}

impl Groups {
    /// The list for the program of instance `id`, which is about to start: its guest reaches those from
    /// its first moment. (Empty on Linux, whose rules go up once it is ready.)
    pub fn starting(&self, id: &str) -> Vec<Backend> {
        let st = self.lock();
        match st.ways {
            Ways::Rules(_) => Vec::new(),
            Ways::Lists(_) => st.backends_of(id),
        }
    }

    /// Instance `id`'s `program` runs in slot `n`, started with the list `told`; until
    /// [`Groups::detach_slot`] it hears of every change.
    pub fn started(&self, id: &str, n: u16, program: Arc<dyn Program>, told: Vec<Backend>) {
        let r = Arc::new(Running {
            instance: id.to_owned(),
            program,
            told: Mutex::new(told),
        });
        {
            let mut st = self.lock();
            let wanted = st.backends_of(id);
            let Ways::Lists(l) = &mut st.ways else { return };
            l.running.insert(n, (r.clone(), wanted));
        }
        let _ = self.tell(&r);
    }

    /// Tells `r` whom its guest may reach by now, unless somebody else did. An error (logged) ended it.
    pub(super) fn tell(&self, r: &Running) -> Result<()> {
        let mut told = r.told.lock().unwrap_or_else(PoisonError::into_inner);
        // Only now: what it is told is the newest there is.
        let wanted = self.lock().backends_of(&r.instance);
        if *told == wanted {
            return Ok(());
        }
        let done = r.program.reach(&wanted);
        if let Err(e) = &done {
            crate::logln!(
                "propel-engine serve: network groups: {} is stopped, as it doesn't take a change of whom it reaches: {e}",
                r.instance
            );
            r.program.end();
        }
        *told = wanted;
        done
    }
}

#[cfg(test)]
mod tests;
