//! When the daemon makes the bases of layered builds ([`crate::build::layered`]): one at a time, in the
//! background, once the caller of the build that wanted it has their answer and no build has run for
//! [`QUIET`]. A base is worth some seconds to a later build and nothing to anybody waiting now, so it
//! gives way:
//!
//! - to a build, before that needs the machine, unless waiting for the base is the quicker way to that
//!   build's own end ([`Queue::make_way`]);
//! - to whatever needs the store alone (`rm`, `prune`, `warm`, …) and to a request short of room
//!   ([`Queue::give_way`]).
//!
//! What gave way is tried again after the next quiet, at most [`TRIES`] times. A wanted base that no turn
//! came for is replaced by what the server's next build wants; those of [`KEPT`] servers are kept.
//!
//! This module only says whose turn it is: the supervisor's thread makes them ([`Queue::next`]).

use crate::digest::Digest;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long no build ran, and nothing made one give way, before a base is made: what comes with a build (a
/// spawn, the removal of the snapshot before) is over by then.
pub const QUIET: Duration = Duration::from_secs(2);
/// How often one base is begun.
const TRIES: u32 = 5;
/// How many servers' wanted bases wait: as many as there are bases ([`crate::layers::MAX_BASES`]).
const KEPT: usize = crate::layers::MAX_BASES;
/// How often a build that waits for a base looks whether it is cancelled.
const LOOK: Duration = Duration::from_millis(50);

/// The bases to make, and the one that is being made. `T` says how.
#[derive(Debug)]
pub struct Queue<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
}

#[derive(Debug)]
struct State<T> {
    /// The first is next.
    wanted: VecDeque<Wanted<T>>,
    now: Option<Now<T>>,
    /// How many builds are running.
    builds: usize,
    /// None is begun before.
    quiet_from: Instant,
    /// How long the last one took that was made.
    lasted: Option<Duration>,
    closed: bool,
}

#[derive(Debug)]
struct Wanted<T> {
    server: Digest,
    what: Arc<T>,
    /// How long the build took that wanted it.
    took: Duration,
    begun: u32,
}

#[derive(Debug)]
struct Now<T> {
    what: Arc<T>,
    took: Duration,
    since: Instant,
    /// [`Turn::nearly_made`].
    is_nearly: bool,
    cancel: Arc<AtomicBool>,
}

/// One base being made, until it is dropped.
#[derive(Debug)]
pub struct Turn<'a, T> {
    queue: &'a Queue<T>,
    wanted: Option<Wanted<T>>,
    pub what: Arc<T>,
    /// Set once it has to give way.
    pub cancel: Arc<AtomicBool>,
}

/// A build that is running, until it is dropped.
#[derive(Debug)]
pub struct Building<'a, T>(&'a Queue<T>);

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Queue {
            state: Mutex::new(State {
                wanted: VecDeque::new(),
                now: None,
                builds: 0,
                quiet_from: Instant::now(),
                lasted: None,
                closed: false,
            }),
            changed: Condvar::new(),
        }
    }
}

impl<T> Queue<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `what` is worth making, says a build of `server` that took so long.
    pub fn want(&self, server: Digest, what: T, took: Duration) {
        let mut s = self.lock();
        s.wanted.retain(|w| w.server != server);
        s.wanted.push_front(Wanted {
            server,
            what: Arc::new(what),
            took,
            begun: 0,
        });
        s.wanted.truncate(KEPT);
        self.changed.notify_all();
    }

    /// A build begins: no base is, until it has ended.
    pub fn building(&self) -> Building<'_, T> {
        self.lock().builds += 1;
        Building(self)
    }

    /// The next base to make, once it is time. `None`: there will be none any more.
    pub fn next(&self) -> Option<Turn<'_, T>> {
        let mut s = self.lock();
        loop {
            if s.closed {
                return None;
            }
            let early = s.quiet_from.saturating_duration_since(Instant::now());
            if s.wanted.is_empty() || s.builds > 0 {
                s = self.changed.wait(s).unwrap_or_else(PoisonError::into_inner);
            } else if !early.is_zero() {
                let waited = self.changed.wait_timeout(s, early);
                s = waited.unwrap_or_else(PoisonError::into_inner).0;
            } else if let Some(mut wanted) = s.wanted.pop_front() {
                wanted.begun += 1;
                let (what, cancel) = (wanted.what.clone(), Arc::new(AtomicBool::new(false)));
                s.now = Some(Now {
                    what: what.clone(),
                    took: wanted.took,
                    since: Instant::now(),
                    is_nearly: false,
                    cancel: cancel.clone(),
                });
                return Some(Turn {
                    queue: self,
                    wanted: Some(wanted),
                    what,
                    cancel,
                });
            }
        }
    }

    /// Whether one is being made.
    pub fn is_making(&self) -> bool {
        self.lock().now.is_some()
    }

    /// Ends the one that is being made, for now, and waits until everything it held is free again. Whether
    /// there was one.
    pub fn give_way(&self) -> bool {
        let mut s = self.lock();
        // None begins while its caller goes on to what it needs.
        s.quiet_from = Instant::now() + QUIET;
        let Some(cancel) = s.now.as_ref().map(|n| n.cancel.clone()) else {
            return false;
        };
        crate::bell::raise(&cancel);
        while s.now.as_ref().is_some_and(|n| Arc::ptr_eq(&n.cancel, &cancel)) {
            s = self.changed.wait(s).unwrap_or_else(PoisonError::into_inner);
        }
        true
    }

    /// A build needs the machine: [`Queue::give_way`], unless the base that is being made would serve it
    /// (`fits`) and is about to be there. The build that wanted that took as long as this one would without
    /// it; with it, this one takes less than half of that. So if the base needs no more than the other half,
    /// it waits, says so (`waits`), and is told whether that is over because the base is there or it was
    /// cancelled (`true`). A base that takes longer than it should gives way after all.
    pub fn make_way(&self, fits: &dyn Fn(&T) -> bool, waits: &mut dyn FnMut()) -> bool {
        let now = {
            let s = self.lock();
            s.now.as_ref().map(|n| {
                // Until one has shown it: it has a whole build to do, behind everything else.
                let whole = s.lasted.unwrap_or(n.took * 3 / 2).max(n.took);
                let is_soon = n.is_nearly || n.since.elapsed() + n.took / 2 >= whole;
                (n.what.clone(), n.cancel.clone(), n.took, is_soon)
            })
        };
        let Some((what, cancel, took, is_soon)) = now else {
            return false;
        };
        if is_soon && fits(&what) {
            waits();
            let until = Instant::now() + took;
            let mut s = self.lock();
            loop {
                if crate::boot::stop_requested()
                    || !s.now.as_ref().is_some_and(|n| Arc::ptr_eq(&n.cancel, &cancel))
                {
                    return true;
                }
                if Instant::now() >= until {
                    break;
                }
                let waited = self.changed.wait_timeout(s, LOOK);
                s = waited.unwrap_or_else(PoisonError::into_inner).0;
            }
        }
        self.give_way();
        false
    }

    /// No base is made any more. The one that is being made ends soon.
    pub fn close(&self) {
        let mut s = self.lock();
        s.closed = true;
        s.wanted.clear();
        if let Some(n) = &s.now {
            crate::bell::raise(&n.cancel);
        }
        self.changed.notify_all();
    }
}

impl<T> Drop for Building<'_, T> {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.builds -= 1;
        s.quiet_from = Instant::now() + QUIET;
        self.0.changed.notify_all();
    }
}

impl<T> Turn<'_, T> {
    /// Only a moment is missing: a build that the base would serve waits for it now.
    pub fn nearly_made(&self) {
        if let Some(n) = &mut self.queue.lock().now {
            n.is_nearly = true;
        }
    }

    /// The base is there: it isn't made again, even if it was to give way, and the next one will take
    /// about as long.
    pub fn made(&mut self) {
        self.wanted = None;
        let mut s = self.queue.lock();
        s.lasted = s.now.as_ref().map(|n| n.since.elapsed());
    }
}

impl<T> Drop for Turn<'_, T> {
    fn drop(&mut self) {
        let mut s = self.queue.lock();
        s.now = None;
        let gave_way = self.cancel.load(Ordering::SeqCst) && !s.closed;
        if let Some(w) = self.wanted.take().filter(|w| gave_way && w.begun < TRIES)
            && s.wanted.len() < KEPT
            && s.wanted.iter().all(|other| other.server != w.server)
        {
            s.wanted.push_back(w);
        }
        self.queue.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(n: u8) -> Digest {
        Digest([n; 32])
    }

    /// `f` as if no build had run for long.
    fn after_quiet<T>(q: &Queue<T>) -> Turn<'_, T> {
        q.lock().quiet_from = Instant::now();
        q.next().unwrap()
    }

    const LONG: Duration = Duration::from_secs(3600);

    #[test]
    fn the_last_wanted_is_made_first_and_each_server_wants_one() {
        let q = Queue::default();
        for (s, what) in [(1, "a"), (2, "b"), (1, "c")] {
            q.want(server(s), what, LONG);
        }
        assert!(!q.is_making());
        let t = after_quiet(&q);
        assert_eq!(*t.what, "c");
        assert!(q.is_making());
        drop(t);
        assert_eq!(*after_quiet(&q).what, "b");
        assert!(q.lock().wanted.is_empty(), "made, and not again");
        for s in 0..9 {
            q.want(server(s), "x", LONG);
        }
        assert_eq!(q.lock().wanted.len(), KEPT);
    }

    #[test]
    fn none_is_made_while_a_build_runs_or_right_after_it() {
        let q = Queue::default();
        let (a, b) = (q.building(), q.building());
        q.want(server(1), (), LONG);
        std::thread::scope(|s| {
            let waits = s.spawn(|| q.next().is_some());
            drop(a);
            std::thread::sleep(Duration::from_millis(30));
            assert!(!q.is_making(), "one build is still running");
            let t = Instant::now();
            drop(b);
            assert!(waits.join().unwrap());
            assert!(t.elapsed() >= QUIET - Duration::from_millis(100), "{t:?}");
        });
    }

    #[test]
    fn one_that_gives_way_is_tried_again_but_not_for_ever() {
        let q = Queue::default();
        assert!(!q.give_way(), "there is none");
        q.want(server(1), "a", LONG);
        for i in 1..=TRIES {
            let t = after_quiet(&q);
            std::thread::scope(|s| {
                let asks = s.spawn(|| q.give_way());
                while !t.cancel.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                assert!(!asks.is_finished(), "it waits for its end");
                drop(t);
                assert!(asks.join().unwrap());
            });
            assert!(q.lock().quiet_from > Instant::now(), "and none begins now");
            assert_eq!(q.lock().wanted.len(), usize::from(i < TRIES));
        }
        // One that was there by then isn't.
        q.want(server(1), "a", LONG);
        let mut t = after_quiet(&q);
        t.cancel.store(true, Ordering::SeqCst);
        t.made();
        drop(t);
        assert!(q.lock().wanted.is_empty());
        // What its server wants meanwhile comes instead.
        q.want(server(1), "b", LONG);
        let t = after_quiet(&q);
        q.want(server(1), "c", LONG);
        t.cancel.store(true, Ordering::SeqCst);
        drop(t);
        assert_eq!(*after_quiet(&q).what, "c");
    }

    #[test]
    fn a_build_waits_for_one_that_serves_it_and_is_nearly_there() {
        const SHORT: Duration = Duration::from_millis(1);
        let q = Queue::default();
        let mut waits = 0;
        assert!(!q.make_way(&|_| true, &mut || waits += 1), "there is none");
        let begun_long_ago = |q: &Queue<_>, ago| {
            let mut s = q.lock();
            s.now.as_mut().unwrap().since -= ago;
        };
        // Hardly begun, half done, of no use, and late: given up each time.
        for (took, ago, fits) in [
            (LONG, SHORT, true),
            (LONG, LONG / 2, true),
            (SHORT, LONG, false),
            (SHORT, LONG, true),
        ] {
            q.want(server(1), "a", took);
            let t = after_quiet(&q);
            if !fits {
                t.nearly_made();
            }
            begun_long_ago(&q, ago);
            std::thread::scope(|s| {
                let b = s.spawn(|| q.make_way(&|_| fits, &mut || ()));
                while !t.cancel.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                drop(t);
                assert!(!b.join().unwrap());
            });
        }
        // The second time it is known how long one takes.
        for (ago, nearly) in [(LONG, false), (LONG / 2, false), (SHORT, true)] {
            q.want(server(1), "a", LONG);
            let mut t = after_quiet(&q);
            begun_long_ago(&q, ago);
            if nearly {
                t.nearly_made();
            }
            std::thread::scope(|s| {
                let b = s.spawn(|| q.make_way(&|what| *what == "a", &mut || waits += 1));
                std::thread::sleep(3 * LOOK);
                assert!(!b.is_finished() && !t.cancel.load(Ordering::SeqCst));
                begun_long_ago(&q, LONG);
                t.made();
                drop(t);
                assert!(b.join().unwrap());
            });
            assert!(q.lock().lasted.replace(LONG) > Some(LONG));
        }
        assert_eq!(waits, 3);
        // A cancelled build doesn't.
        q.want(server(1), "a", LONG);
        let _t = after_quiet(&q);
        begun_long_ago(&q, LONG);
        let cancelled = Arc::new(AtomicBool::new(true));
        assert!(crate::boot::with_cancel(cancelled, || q.make_way(&|_| true, &mut || ())));
    }

    #[test]
    fn none_is_made_once_it_is_closed() {
        let q = Queue::default();
        q.want(server(1), "a", LONG);
        let t = after_quiet(&q);
        q.want(server(2), "b", LONG);
        q.close();
        assert!(t.cancel.load(Ordering::SeqCst));
        drop(t);
        assert!(q.next().is_none());
        let q = Queue::<()>::default();
        std::thread::scope(|s| {
            let waits = s.spawn(|| q.next().is_none());
            q.close();
            assert!(waits.join().unwrap());
        });
    }
}
