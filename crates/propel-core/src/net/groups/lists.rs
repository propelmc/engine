//! A group's links on macOS, where a VM's own program is its network: each proxy's program has the list
//! of the backends its guest may reach and connects to them itself (`propel_vmhost`'s `net`). There
//! are no rules, no routes, and nothing in between.
//!
//! - **A backend is named by its instance**, not by an address of the Mac: its program finds that VM's own
//!   socket by it. An instance's id is never used again, so a list that is out of date leads to a VM that
//!   is gone, or that is what it says, and never to something else that listens on this machine.
//! - **A VM starts with an empty list**, and its program is told the right one as soon as it runs
//!   ([`Groups::started`]), before anybody hears that the server is ready. A list that came with the start
//!   could be out of date by the time the program can be told so.
//! - **Whoever changes a group waits until each of its proxies has said that it goes by the new list**,
//!   its connections to others cut: also if somebody else is telling it just then. All of them are told at
//!   once, and not with the registry locked, so that neither another proxy nor another group waits for a
//!   program that takes its time. Each is told by one thread at a time, of the group as it is by then, so
//!   that an older list never comes after a newer one.
//! - **A program that doesn't answer is ended**, and its server with it: nobody could take a link from
//!   it any more.
//! - A backend's program isn't told anything, nor is one of a server outside any group.

use super::{Groups, Net, Registry, Ways};
use crate::{PropelError, Result};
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
    /// Ends it, and returns once it is gone; `why`, for whoever asks what became of its server.
    fn end(&self, why: String);
}

#[derive(Debug)]
pub(super) struct Running {
    instance: String,
    program: Arc<dyn Program>,
    /// The list it goes by. Locked while it is told another.
    told: Mutex<Vec<Backend>>,
}

/// The programs that run, by slot.
#[derive(Debug, Default)]
pub struct Lists {
    running: BTreeMap<u16, Arc<Running>>,
}

impl Lists {
    /// Those of `net`'s proxies.
    pub(super) fn proxies(&self, net: &Net) -> Vec<Arc<Running>> {
        let all = self.running.values();
        all.filter(|r| net.is_proxy(&r.instance)).cloned().collect()
    }

    pub(super) fn forget(&mut self, n: u16) {
        self.running.remove(&n);
    }
}

impl Registry {
    /// The backends that instance `id` reaches as a proxy: those that are ready, by service address.
    fn backends_of(&self, id: &str) -> Vec<Backend> {
        self.ready_backends(id)
            .map(|(service, instance, _)| Backend {
                service,
                instance: instance.to_owned(),
            })
            .collect()
    }
}

impl Groups {
    /// Instance `id`'s `program`, whose guest reaches nobody yet, runs in slot `n`: it has its list on
    /// return, and hears of every change until [`Groups::detach_slot`]. An error: it was ended.
    pub fn started(&self, id: &str, n: u16, program: Arc<dyn Program>) -> Result<()> {
        let r = Arc::new(Running {
            instance: id.to_owned(),
            program,
            told: Mutex::default(),
        });
        match &mut self.lock().ways {
            Ways::Rules(_) => return Ok(()),
            Ways::Lists(l) => l.running.insert(n, r.clone()),
        };
        self.tell_one(&r)
    }

    /// [`Groups::tell_one`] for each of `all`, at the same time.
    pub(super) fn tell(&self, all: &[Arc<Running>]) -> Result<()> {
        std::thread::scope(|s| {
            let told: Vec<_> = all.iter().map(|r| s.spawn(|| self.tell_one(r))).collect();
            told.into_iter()
                .map(|t| {
                    t.join()
                        .unwrap_or_else(|_| Err(PropelError::Internal("telling a proxy panicked".into())))
                })
                .fold(Ok(()), Result::and)
        })
    }

    /// Tells `r` whom its guest may reach by now, unless it knows. An error (logged) ended it.
    fn tell_one(&self, r: &Running) -> Result<()> {
        let mut told = r.told.lock().unwrap_or_else(PoisonError::into_inner);
        // Only now: what it is told is the newest there is.
        let wanted = self.lock().reg.backends_of(&r.instance);
        if *told == wanted {
            return Ok(());
        }
        let done = r.program.reach(&wanted);
        if let Err(e) = &done {
            let e = e.bare_message();
            let why = format!("stopped, as it didn't take a change of its network: {e}");
            crate::logln!("propel-engine serve: network groups: {}: {why}", r.instance);
            r.program.end(why);
        }
        *told = wanted;
        done
    }
}

#[cfg(test)]
mod tests;
