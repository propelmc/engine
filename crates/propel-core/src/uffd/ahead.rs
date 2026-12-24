//! What a waking guest's memory is loaded with before the guest asks for it: the pages it asked for on
//! its last wake ([`First`]), in that order, by [`HELPERS`] threads beside the one that answers its
//! faults. A guest that never woke before has no such list: there each fault brings the [`NEXT`] pages
//! after it too, until the guest answers. That saves half of its waits, and three in four of those pages
//! are asked for.

use crate::first::First;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// Threads that load pages ahead, where the host has a CPU for each and one more.
pub const HELPERS: usize = 3;
/// The pages after one asked for that come with it, for a guest nothing is known about.
const NEXT: u64 = 2;

/// Pages are counted in the source's blocks.
#[derive(Debug)]
pub struct Ahead {
    known: First,
    state: Mutex<State>,
    more: Condvar,
}

#[derive(Debug)]
struct State {
    /// To be loaded, the next first.
    pages: VecDeque<u64>,
    /// More may come: each fault adds to them.
    open: bool,
    /// What the guest was given until it answered, in that order.
    given: Vec<u64>,
    /// It answered.
    settled: bool,
    /// No thread is to load anything any more.
    stopped: bool,
}

impl Ahead {
    pub fn new(known: First) -> Ahead {
        Ahead {
            state: Mutex::new(State {
                pages: known.ahead().collect(),
                open: known.is_unknown(),
                given: Vec::new(),
                settled: false,
                stopped: false,
            }),
            more: Condvar::new(),
            known,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next page to load; waits for one while more may come. `None`: there are no more.
    pub fn take(&self) -> Option<u64> {
        let mut s = self.state();
        loop {
            if let Some(p) = s.pages.pop_front() {
                return Some(p);
            }
            if !s.open {
                return None;
            }
            s = self.more.wait(s).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The guest asked for `page`, which nobody had loaded.
    pub fn asked(&self, page: u64) {
        let mut s = self.state();
        if s.open {
            s.pages.extend(page + 1..=page + NEXT);
            self.more.notify_all();
        }
    }

    /// The guest has `page` now.
    pub fn given(&self, page: u64) {
        let mut s = self.state();
        if !s.settled {
            s.given.push(page);
        }
    }

    /// The guest answers: what it asks for from here on is no part of its wake.
    pub fn settle(&self) {
        let mut s = self.state();
        s.settled = true;
        if s.open {
            self.close(s);
        }
    }

    /// No page is loaded ahead any more, not even one a thread took already.
    fn stop(&self) {
        let mut s = self.state();
        s.stopped = true;
        self.close(s);
    }

    fn close(&self, mut s: MutexGuard<'_, State>) {
        s.open = false;
        s.pages.clear();
        self.more.notify_all();
    }

    /// Whether a page that was taken needn't be loaded any more. That there are no others left doesn't
    /// mean it: the guest may be waiting for this one.
    pub fn stopped(&self) -> bool {
        self.state().stopped
    }

    /// What the guest's next wake begins with, once this one answered.
    pub fn learned(&self) -> Option<First> {
        let s = self.state();
        (s.settled && !s.given.is_empty()).then(|| self.known.next(s.given.clone()))
    }
}

/// Stops it when dropped, so in a panic too: the threads that wait for a page would never end.
#[derive(Debug)]
pub struct StopOnDrop<'a>(pub &'a Ahead);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: u64 = 2 << 20;

    fn all(a: &Ahead) -> Vec<u64> {
        std::iter::from_fn(|| a.take()).collect()
    }

    #[test]
    fn a_known_guests_pages_come_in_its_order_whatever_it_asks_for() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![19, 1, 1006, 17, 4]));
        a.asked(300);
        assert_eq!(a.learned(), None, "it hasn't answered");
        // 1 and 17 are left out this time.
        assert_eq!(a.take(), Some(19));
        a.given(19);
        a.given(300);
        a.settle();
        a.given(7);
        assert_eq!(all(&a), [1006, 4], "the rest is still loaded");
        assert!(!a.stopped(), "the guest may wait for the last one");
        let l = a.learned().unwrap();
        assert_eq!(l, First::unknown(PAGE).next(vec![]).next(vec![19, 300]));
    }

    #[test]
    fn an_unknown_guests_faults_bring_the_next_pages_until_it_answers() {
        let a = Ahead::new(First::unknown(PAGE));
        a.asked(5);
        assert_eq!((a.take(), a.take()), (Some(6), Some(7)));
        a.given(5);
        std::thread::scope(|s| {
            let waits = s.spawn(|| (a.take(), a.take(), a.take()));
            a.asked(40);
            while !a.state().pages.is_empty() {
                std::thread::yield_now();
            }
            a.settle();
            assert_eq!(waits.join().unwrap(), (Some(41), Some(42), None));
        });
        a.asked(50);
        assert_eq!(a.take(), None);
        assert_eq!(a.learned(), Some(First::unknown(PAGE).next(vec![5])));
    }

    #[test]
    fn a_stop_ends_it_at_once() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![2, 3]));
        assert!(!a.stopped());
        drop(StopOnDrop(&a));
        assert!(a.stopped());
        assert_eq!(a.take(), None);
        a.settle();
        assert_eq!(a.learned(), None, "nothing was learned");
    }
}
