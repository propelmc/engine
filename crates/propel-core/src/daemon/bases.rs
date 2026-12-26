//! When the daemon makes the bases of layered builds ([`crate::build::layered`]): one at a time, in the
//! background, once the caller of the build that wanted it has their answer and no build has run for
//! [`QUIET`]. A base is worth some seconds to a later build and nothing to anybody waiting now, so it
//! gives way:
//!
//! - to a build, before that needs the machine, unless waiting for the base is the quicker way to that
//!   build's own end ([`Queue::make_way`]);
//! - to whatever needs the store alone (`rm`, `prune`, `warm`, …) and to a request short of room
//!   ([`Queue::give_way`]), unless that can have small pages instead ([`Queue::give_way_for`]).
//!
//! It only gets the CPU that nobody else wants ([`crate::behind`]), but whoever waits for it or for its end
//! doesn't wait for that: it goes on like any other work then, and what has to give way loses its VM at once,
//! whatever that was in the middle of. What is left for it to do is some files' removal. Should even that take
//! longer than [`GIVES_WAY_WITHIN`], nobody waits any more.
//!
//! What gave way is tried again after the next quiet, at most [`TRIES`] times. One that the host had no room
//! for stays wanted, however long that lasts, and the room is looked at every [`ROOM_AGAIN`]: right after a
//! build there is the least of it. A wanted base that no turn came for goes when a later build says that nobody
//! needs it any more ([`Queue::want`]); of the others [`KEPT`] are kept.
//!
//! This module only says whose turn it is: the supervisor's thread makes them ([`Queue::next`]).

use crate::behind::Behind;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long no build ran, and nothing made one give way, before a base is made: what comes with a build (a
/// spawn, the removal of the snapshot before) is over by then.
pub const QUIET: Duration = Duration::from_secs(2);
/// How long after a base found no room the next one is looked at.
const ROOM_AGAIN: Duration = Duration::from_secs(10);
/// How often one base is begun.
const TRIES: u32 = 5;
/// How many wanted bases wait: as many as there are bases ([`crate::layers::MAX_BASES`]).
const KEPT: usize = crate::layers::MAX_BASES;
/// How long anybody waits for a base to be out of the way.
const GIVES_WAY_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// How often whoever waits looks whether they are cancelled.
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
    what: Arc<T>,
    /// How long the build took that wanted it.
    took: Duration,
    begun: u32,
    /// There was no room for it so far.
    has_no_room: bool,
}

#[derive(Debug)]
struct Now<T> {
    what: Arc<T>,
    took: Duration,
    since: Instant,
    work: Arc<Behind>,
    /// Nobody needs it any more, so it isn't tried again.
    is_outdated: bool,
}

/// One base being made, until it is dropped.
#[derive(Debug)]
pub struct Turn<'a, T> {
    queue: &'a Queue<T>,
    wanted: Option<Wanted<T>>,
    pub what: Arc<T>,
    /// The making: its VMs are to be this one's, and it ends once it has to give way.
    pub work: Arc<Behind>,
    /// It is to be tried again ([`Turn::no_room`]).
    waits_for_room: bool,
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

impl<T> State<T> {
    /// How long until the next base is begun. `None`: not before something changes.
    fn begins_in(&self) -> Option<Duration> {
        let is_one = self.builds == 0 && !self.wanted.is_empty();
        is_one.then(|| self.quiet_from.saturating_duration_since(Instant::now()))
    }
}

impl<T> Queue<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `what`, if anything, is worth making, says a build that took so long; and no more is what
    /// `is_outdated`.
    pub fn want(&self, what: Option<T>, took: Duration, is_outdated: impl Fn(&T) -> bool) {
        let mut s = self.lock();
        s.wanted.retain(|w| !is_outdated(&w.what));
        if let Some(n) = &mut s.now {
            n.is_outdated |= is_outdated(&n.what);
        }
        if let Some(what) = what {
            s.wanted.push_front(Wanted {
                what: Arc::new(what),
                took,
                begun: 0,
                has_no_room: false,
            });
        }
        s.wanted.truncate(KEPT);
        self.changed.notify_all();
    }

    /// A build begins: no base is, until it has ended.
    pub fn building(&self) -> Building<'_, T> {
        self.lock().builds += 1;
        Building(self)
    }

    /// The next base to make, once it is time: by the calling thread, which goes behind all others for it.
    /// `None`: there will be none any more.
    pub fn next(&self) -> Option<Turn<'_, T>> {
        let mut s = self.lock();
        loop {
            if s.closed {
                return None;
            }
            let begins_in = s.begins_in();
            if let Some(early) = begins_in.filter(|d| !d.is_zero()) {
                let waited = self.changed.wait_timeout(s, early);
                s = waited.unwrap_or_else(PoisonError::into_inner).0;
            } else if let Some(mut wanted) = begins_in.and_then(|_| s.wanted.pop_front()) {
                wanted.begun += 1;
                let (what, work) = (wanted.what.clone(), Behind::here());
                s.now = Some(Now {
                    what: what.clone(),
                    took: wanted.took,
                    since: Instant::now(),
                    work: work.clone(),
                    is_outdated: false,
                });
                return Some(Turn {
                    queue: self,
                    wanted: Some(wanted),
                    what,
                    work,
                    waits_for_room: false,
                });
            } else {
                s = self.changed.wait(s).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    /// Whether one is being made.
    pub fn is_making(&self) -> bool {
        self.lock().now.is_some()
    }

    /// Ends the one that is being made, for now. Whether there was one, and all that it held is free again:
    /// for that it waits, but not for long, and not once its caller is cancelled.
    pub fn give_way(&self) -> bool {
        let now = {
            let mut s = self.lock();
            // None begins while its caller goes on to what it needs.
            s.quiet_from = Instant::now() + QUIET;
            s.now.as_ref().map(|n| n.work.clone())
        };
        now.is_some_and(|work| {
            work.end();
            self.wait_for_end(&work, GIVES_WAY_WITHIN)
        })
    }

    /// [`Queue::give_way`] to a request that was refused as `short`: not for want of 2 MiB pages where it
    /// `falls_back` to small ones. On a host with its memory in pieces every start asks for some first, and a base is
    /// only begun [`TRIES`] times.
    pub fn give_way_for(&self, short: &crate::PropelError, falls_back: bool) -> bool {
        !crate::snapshots::small_pages_do(short, falls_back) && self.give_way()
    }

    /// Waits until this one is made or given up. `false`: it takes longer than `most`, or the caller is
    /// cancelled.
    fn wait_for_end(&self, work: &Arc<Behind>, most: Duration) -> bool {
        let until = Instant::now() + most;
        let mut s = self.lock();
        while s.now.as_ref().is_some_and(|n| Arc::ptr_eq(&n.work, work)) {
            if crate::boot::stop_requested() || Instant::now() >= until {
                return false;
            }
            let waited = self.changed.wait_timeout(s, LOOK);
            s = waited.unwrap_or_else(PoisonError::into_inner).0;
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
                let is_soon = n.since.elapsed() + n.took / 2 >= whole;
                (n.what.clone(), n.work.clone(), n.took, is_soon)
            })
        };
        let Some((what, work, took, is_soon)) = now else {
            return false;
        };
        if is_soon && fits(&what) {
            waits();
            work.hurry();
            if self.wait_for_end(&work, took) || crate::boot::stop_requested() {
                return true;
            }
        }
        self.give_way();
        false
    }

    /// No base is made any more. The one that is being made ends soon.
    pub fn close(&self) {
        let now = {
            let mut s = self.lock();
            s.closed = true;
            s.wanted.clear();
            self.changed.notify_all();
            s.now.as_ref().map(|n| n.work.clone())
        };
        if let Some(work) = now {
            work.end();
        }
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
    /// It is over, however it ended. `is_made`: the base is there. Requests may wait for what follows, but
    /// nobody can hurry it once the turn has gone, so from here on it goes on like any other work for as long
    /// as the caller has [`Turn::work`]. `released`: whoever is short of room may have what it held.
    pub fn over(mut self, is_made: bool, released: impl FnOnce()) {
        self.work.hurry();
        if is_made {
            self.made();
        }
        drop(self);
        released();
    }

    /// The base is there: it isn't made again, even if it was to give way, and the next one will take
    /// about as long.
    fn made(&mut self) {
        self.wanted = None;
        let mut s = self.queue.lock();
        s.lasted = s.now.as_ref().map(|n| n.since.elapsed());
    }

    /// The host has no room for it now, so it isn't begun. Whether that is news.
    pub fn no_room(mut self) -> bool {
        self.waits_for_room = true;
        self.wanted.as_mut().is_some_and(|w| {
            w.begun -= 1;
            !std::mem::replace(&mut w.has_no_room, true)
        })
    }
}

impl<T> Drop for Turn<'_, T> {
    fn drop(&mut self) {
        let mut s = self.queue.lock();
        let is_outdated = s.now.take().is_some_and(|n| n.is_outdated);
        if self.waits_for_room {
            s.quiet_from = s.quiet_from.max(Instant::now() + ROOM_AGAIN);
        }
        let is_again = (self.waits_for_room || self.work.is_ended()) && !s.closed && !is_outdated;
        if let Some(w) = self.wanted.take().filter(|w| is_again && w.begun < TRIES)
            && s.wanted.len() < KEPT
        {
            s.wanted.push_back(w);
        }
        self.queue.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    impl<T> Queue<T> {
        /// It wants this too.
        fn also(&self, what: T, took: Duration) {
            self.want(Some(what), took, |_| false);
        }
    }

    /// `f` as if no build had run for long.
    fn after_quiet<T>(q: &Queue<T>) -> Turn<'_, T> {
        q.lock().quiet_from = Instant::now();
        q.next().unwrap()
    }

    const LONG: Duration = Duration::from_secs(3600);

    fn until_ended<T>(t: &Turn<'_, T>) {
        while !t.work.is_ended() {
            std::thread::yield_now();
        }
    }

    #[derive(Debug, Default)]
    struct Vm {
        ends: AtomicU32,
        hurries: AtomicU32,
    }

    impl crate::behind::Running for Vm {
        fn end(&self) {
            self.ends.fetch_add(1, Ordering::SeqCst);
        }
        fn hurry(&self) {
            self.hurries.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn the_last_wanted_is_made_first_unless_nobody_needs_it_any_more() {
        let q = Queue::default();
        for what in ["a", "b"] {
            q.also(what, LONG);
        }
        q.want(Some("c"), LONG, |w| *w == "a");
        assert!(!q.is_making());
        let t = after_quiet(&q);
        assert_eq!(*t.what, "c");
        assert!(q.is_making());
        drop(t);
        assert_eq!(*after_quiet(&q).what, "b");
        assert!(q.lock().wanted.is_empty(), "made, and not again");
        for _ in 0..9 {
            q.also("x", LONG);
        }
        assert_eq!(q.lock().wanted.len(), KEPT);
        // A build may want none, and say so of what is there and of the one that is being made.
        let t = after_quiet(&q);
        q.want(None, LONG, |_| true);
        assert!(q.lock().wanted.is_empty());
        t.work.end();
        drop(t);
        assert!(q.lock().wanted.is_empty(), "given up, for good");
    }

    #[test]
    fn none_is_made_while_a_build_runs_or_right_after_it() {
        let q = Queue::default();
        let (a, b) = (q.building(), q.building());
        q.also((), LONG);
        assert_eq!(q.lock().begins_in(), None);
        drop(a);
        assert_eq!(q.lock().begins_in(), None, "one build is still running");
        drop(b);
        let quiet_from = q.lock().quiet_from;
        assert!(quiet_from > Instant::now() + QUIET / 2);
        assert!(q.lock().begins_in().is_some());
        // And then it is, by whoever has waited since before.
        let c = q.building();
        std::thread::scope(|s| {
            let waits = s.spawn(|| q.next().map(|_| Instant::now()));
            drop(c);
            let quiet_from = {
                let mut s = q.lock();
                s.quiet_from = Instant::now() + 3 * LOOK;
                q.changed.notify_all();
                s.quiet_from
            };
            assert!(waits.join().unwrap().unwrap() >= quiet_from);
        });
    }

    #[test]
    fn one_that_gives_way_is_tried_again_but_not_for_ever() {
        let q = Queue::default();
        assert!(!q.give_way(), "there is none");
        q.also("a", LONG);
        for i in 1..=TRIES {
            let t = after_quiet(&q);
            std::thread::scope(|s| {
                let asks = s.spawn(|| q.give_way());
                until_ended(&t);
                assert!(!asks.is_finished(), "it waits for its end");
                drop(t);
                assert!(asks.join().unwrap());
            });
            assert!(q.lock().quiet_from > Instant::now(), "and none begins now");
            assert_eq!(q.lock().wanted.len(), usize::from(i < TRIES));
        }
        // One that was there by then isn't.
        q.also("a", LONG);
        let mut t = after_quiet(&q);
        t.work.end();
        t.made();
        drop(t);
        assert!(q.lock().wanted.is_empty());
        // What a later build wants instead takes its place.
        q.also("b", LONG);
        let t = after_quiet(&q);
        q.want(Some("c"), LONG, |w| *w == "b");
        t.work.end();
        drop(t);
        assert_eq!(*after_quiet(&q).what, "c");
        assert!(q.lock().wanted.is_empty());
    }

    #[test]
    fn one_without_room_stays_wanted_until_there_is_some() {
        let q = Queue::default();
        q.also("a", LONG);
        for i in 0..2 * TRIES {
            assert_eq!(after_quiet(&q).no_room(), i == 0, "said once");
            let s = q.lock();
            assert!(s.quiet_from > Instant::now() + ROOM_AGAIN / 2, "not at once");
            assert_eq!(s.wanted.len(), 1);
        }
        q.want(Some("b"), LONG, |w| *w == "a");
        assert_eq!(*after_quiet(&q).what, "b");
        assert!(q.lock().wanted.is_empty());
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
            q.also("a", took);
            let t = after_quiet(&q);
            begun_long_ago(&q, ago);
            std::thread::scope(|s| {
                let b = s.spawn(|| q.make_way(&|_| fits, &mut || ()));
                until_ended(&t);
                drop(t);
                assert!(!b.join().unwrap());
            });
        }
        // The second time it is known how long one takes.
        for ago in [LONG, LONG / 2] {
            q.also("a", LONG);
            let mut t = after_quiet(&q);
            let vm = Arc::new(Vm::default());
            t.work.runs(vm.clone());
            begun_long_ago(&q, ago);
            std::thread::scope(|s| {
                let b = s.spawn(|| q.make_way(&|what| *what == "a", &mut || waits += 1));
                let t0 = Instant::now();
                while vm.hurries.load(Ordering::SeqCst) == 0 && t0.elapsed() < Duration::from_secs(60) {
                    std::thread::yield_now();
                }
                std::thread::sleep(3 * LOOK);
                assert!(!b.is_finished() && !t.work.is_ended());
                assert_eq!(vm.hurries.load(Ordering::SeqCst), 1, "somebody waits");
                begun_long_ago(&q, LONG);
                t.made();
                drop(t);
                assert!(b.join().unwrap());
            });
            assert!(q.lock().lasted.replace(LONG) > Some(LONG));
        }
        assert_eq!(waits, 2);
        // A cancelled build doesn't.
        q.also("a", LONG);
        let _t = after_quiet(&q);
        begun_long_ago(&q, LONG);
        let cancelled = Arc::new(AtomicBool::new(true));
        assert!(crate::boot::with_cancel(cancelled, || q.make_way(&|_| true, &mut || ())));
    }

    /// Whether it was made or not: what it held is free by the time that is said, and nobody waits for the rest
    /// of it at the lowest priority.
    #[test]
    fn its_room_is_free_when_the_others_hear_of_it() {
        let q = Queue::default();
        for is_made in [true, false] {
            q.also("a", LONG);
            let t = after_quiet(&q);
            let (work, vm) = (t.work.clone(), Arc::new(Vm::default()));
            work.runs(vm.clone());
            if !is_made {
                work.end();
            }
            let mut heard = 0;
            t.over(is_made, || {
                assert!(!q.is_making());
                heard += 1;
            });
            assert_eq!((heard, vm.hurries.load(Ordering::SeqCst)), (1, 1));
            assert_eq!(q.lock().wanted.len(), usize::from(!is_made), "tried again?");
        }
    }

    #[test]
    fn a_base_doesnt_give_way_for_2_mib_pages_where_small_ones_do() {
        let short = |resource: &str| crate::PropelError::CapacityExhausted {
            unit: "pages".into(),
            resource: resource.into(),
            need: 2,
            available: 1,
            retry_after_s: 1,
        };
        let in_pieces = short("memory (the host could make only 1 of 2 2 MiB pages)");
        for (falls_back, e, gives_way) in [
            (true, &in_pieces, false),
            (true, &short("memory"), true),
            (false, &in_pieces, true),
        ] {
            let q = Queue::default();
            q.also("a", LONG);
            let t = after_quiet(&q);
            let work = t.work.clone();
            std::thread::scope(|s| {
                let asks = s.spawn(|| q.give_way_for(e, falls_back));
                if gives_way {
                    until_ended(&t);
                    drop(t);
                }
                assert_eq!(asks.join().unwrap(), gives_way);
                assert_eq!(work.is_ended(), gives_way);
            });
        }
    }

    /// Its VM is gone at once; the rest of it, on a busy machine, may take however long.
    #[test]
    fn nobody_waits_for_ever() {
        let q = Queue::default();
        q.also("a", LONG);
        let t = after_quiet(&q);
        let vm = Arc::new(Vm::default());
        t.work.runs(vm.clone());
        let begun = Instant::now();
        assert!(!q.give_way(), "it still holds the store");
        assert!(begun.elapsed() >= GIVES_WAY_WITHIN);
        assert_eq!(vm.ends.load(Ordering::SeqCst), 1);
        assert_eq!(vm.hurries.load(Ordering::SeqCst), 1);
        // Nor a caller who is cancelled themselves.
        let cancelled = Arc::new(AtomicBool::new(true));
        assert!(!crate::boot::with_cancel(cancelled, || q.wait_for_end(&t.work, LONG)));
        drop(t);
        assert!(!q.give_way(), "there is none any more");
    }

    #[test]
    fn none_is_made_once_it_is_closed() {
        let q = Queue::default();
        q.also("a", LONG);
        let t = after_quiet(&q);
        q.also("b", LONG);
        q.close();
        assert!(t.work.is_ended());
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
