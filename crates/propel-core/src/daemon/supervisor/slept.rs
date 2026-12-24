//! A Mac that sleeps stops its guests, their clocks with them: once it is awake again, every running
//! server's clock is set to the host's as after a restore. (On Linux, hosts that run servers don't
//! sleep.)
//!
//! Each server is followed by itself ([`Clocks`]): one that was still starting, or whose guest didn't
//! answer, is behind until its own clock is right, not only at the look after the sleep.

use super::Inner;
use crate::Result;
use crate::vsock::{GuestClock, step_clock};
use propel_proto::api::{ClockFrom, InstanceState};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How often it is looked at: a server is this much behind at most.
const LOOK: Duration = Duration::from_secs(2);
const STEP: Duration = Duration::from_secs(5);
/// Less than this isn't worth a step (and reading two clocks takes a moment).
const NAP: Duration = Duration::from_millis(100);

/// How long this Mac slept since it started: one clock counts that, the other doesn't.
fn slept() -> Duration {
    let now = |clock| {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a live timespec.
        unsafe { libc::clock_gettime(clock, &raw mut t) };
        let nanos = u32::try_from(t.tv_nsec).unwrap_or(0);
        Duration::new(u64::try_from(t.tv_sec).unwrap_or(0), nanos)
    };
    let awake = now(libc::CLOCK_UPTIME_RAW);
    now(libc::CLOCK_MONOTONIC_RAW).saturating_sub(awake)
}

/// A live server.
#[derive(Debug, Clone)]
struct Server {
    id: String,
    uds: PathBuf,
    offset_ms: i64,
    /// It runs, and its clock follows the host's.
    follows: bool,
}

impl Server {
    fn set_right(&self) -> Result<()> {
        let clock = GuestClock::new(ClockFrom::Host, self.offset_ms);
        step_clock(&self.uds, clock, false, STEP).map(drop)
    }
}

/// How right a server's clock is, by how long this Mac had slept.
#[derive(Debug, Clone, Copy)]
struct Clock {
    /// When it was last known to be right.
    right: Duration,
    /// When it last couldn't be set: said once a sleep.
    failed: Option<Duration>,
}

/// The clocks of the live servers, from look to look.
#[derive(Debug, Default)]
struct Clocks {
    clocks: BTreeMap<String, Clock>,
    /// How long this Mac had slept by the last look.
    looked: Duration,
}

impl Clocks {
    /// Of `live` (all there are), those whose clock this Mac's sleep left behind are `set` right, side by
    /// side; how many were. `slept`: how long it slept until now.
    fn look(
        &mut self,
        live: &[Server],
        slept: Duration,
        set: impl Fn(&Server) -> Result<()> + Sync,
    ) -> usize {
        // One that came since the last look got its clock from its restore, after that.
        let new = Clock {
            right: std::mem::replace(&mut self.looked, slept),
            failed: None,
        };
        self.clocks.retain(|id, _| live.iter().any(|s| s.id == *id));
        for s in live {
            self.clocks.entry(s.id.clone()).or_insert(new);
        }
        let nap = |since: Duration| slept.saturating_sub(since) >= NAP;
        let behind = live.iter().filter(|s| s.follows && nap(self.clocks[&s.id].right));
        let results: Vec<(&Server, Result<()>)> = std::thread::scope(|t| {
            let set = &set;
            let each: Vec<_> = behind.map(|s| (s, t.spawn(move || set(s)))).collect();
            let done = each.into_iter().map(|(s, h)| (s, h.join()));
            done.filter_map(|(s, r)| Some((s, r.ok()?))).collect()
        });
        let mut n = 0;
        for (s, r) in results {
            let Some(c) = self.clocks.get_mut(&s.id) else {
                continue;
            };
            match r {
                Ok(()) => {
                    c.right = slept;
                    n += 1;
                }
                Err(e) if c.failed.is_none_or(nap) => {
                    c.failed = Some(slept);
                    crate::logln!(
                        "propel-engine serve: {}: its clock is behind since this Mac slept, trying on: {e}",
                        s.id
                    );
                }
                Err(_) => {}
            }
        }
        n
    }
}

impl Inner {
    /// Looks after the clocks until the shutdown.
    pub(super) fn start_clocks(self: &Arc<Self>) {
        let me = self.clone();
        let started = std::thread::Builder::new().name("clocks".into()).spawn(move || {
            let mut clocks = Clocks {
                looked: slept(),
                ..Clocks::default()
            };
            while !me.keeper_stop.sleep(LOOK) {
                let (before, now) = (clocks.looked, slept());
                let set = clocks.look(&me.clocks(), now, Server::set_right);
                let nap = now.saturating_sub(before);
                if nap >= NAP {
                    crate::logln!("propel-engine serve: this Mac slept for {} s", nap.as_secs());
                }
                if set > 0 {
                    crate::logln!("propel-engine serve: {set} server clock(s) set right after its sleep");
                }
            }
        });
        if let Err(e) = started {
            crate::logln!("propel-engine serve: servers fall behind while this Mac sleeps ({e})");
        }
    }

    fn clocks(&self) -> Vec<Server> {
        super::guard(&self.table)
            .live
            .iter()
            .map(|(id, l)| {
                let r = l.recorder.get();
                Server {
                    uds: crate::instance::dir_of(self.run(), id).join(crate::fc::config::VSOCK_UDS),
                    id: id.clone(),
                    offset_ms: r.clock_offset_ms,
                    follows: r.instance.state == InstanceState::Ready && r.clock_from == ClockFrom::Host,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(id: &str, follows: bool) -> Server {
        Server {
            id: id.into(),
            uds: "/nowhere/v.sock".into(),
            offset_ms: 0,
            follows,
        }
    }

    #[test]
    fn a_macs_sleep_is_what_one_clock_missed() {
        let before = slept();
        std::thread::sleep(Duration::from_millis(5));
        assert!(slept().saturating_sub(before) < NAP, "it was awake");
        assert!(server("ins_x", true).set_right().is_err());
    }

    #[test]
    fn each_server_is_behind_until_its_own_clock_is_right() {
        let secs = Duration::from_secs;
        let mut c = Clocks {
            looked: secs(100),
            ..Clocks::default()
        };
        // Whom a look sets right; the guest of `fails` doesn't answer.
        let look = |c: &mut Clocks, live: &[Server], slept: Duration, fails: &str| {
            let asked = std::sync::Mutex::new(Vec::new());
            let n = c.look(live, slept, |s| {
                asked.lock().unwrap().push(s.id.clone());
                if s.id == fails {
                    return Err(crate::PropelError::Internal("no answer".into()));
                }
                Ok(())
            });
            let mut asked = asked.into_inner().unwrap();
            asked.sort();
            (asked, n)
        };
        let none = (Vec::<String>::new(), 0);
        let up = [server("a", true), server("b", true), server("own", false)];
        assert_eq!(look(&mut c, &up, secs(100), ""), none, "it never slept");
        // While it slept, one more started; one guest doesn't answer at once.
        let mut all = up.to_vec();
        all.push(server("starting", false));
        let ab = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(look(&mut c, &all, secs(160), "b"), (ab, 1));
        assert_eq!(look(&mut c, &all, secs(160), "b"), (vec!["b".into()], 0));
        assert_eq!(c.clocks["b"].failed, Some(secs(160)));
        all[3].follows = true;
        let rest = vec!["b".to_owned(), "starting".to_owned()];
        assert_eq!(look(&mut c, &all, secs(160), ""), (rest, 2));
        assert_eq!(look(&mut c, &all, secs(160), ""), none);
        // One that came after the sleep is right, one that came around it is set once more.
        all.push(server("late", true));
        assert_eq!(look(&mut c, &all, secs(160), ""), none);
        all.push(server("later", true));
        assert_eq!(look(&mut c, &all, secs(200), "").1, 5);
        // The ended are forgotten.
        assert_eq!(look(&mut c, &up, secs(200), ""), none);
        assert_eq!(c.clocks.len(), 3);
    }
}
