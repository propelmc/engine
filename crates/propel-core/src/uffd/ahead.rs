//! What a waking guest's memory is loaded with before the guest asks for it: the pages it asked for on
//! its last wake ([`First`]), in that order, by helping threads beside the one that answers its faults (as
//! many as the source wants: [`PageSource::helpers`](crate::pagesource::PageSource::helpers)). A guest that
//! never woke before has no such list: there each fault brings the [`NEXT`] pages after it too, until the
//! guest answers. That saves half of its waits, and three in four of those pages are asked for.
//!
//! **Faults come first.** A guest asks for several pages at once, and one thread that answers in turn
//! has them wait for each other: 28 ms on a wake from an object store, where a page took 7. So whichever
//! helper is free takes a fault before any page nobody asked for, and those that no helper is free for are
//! the thread's own: none waits for pages that are only loaded ahead.

use crate::first::First;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// The pages after one asked for that come with it, for a guest nothing is known about.
const NEXT: u64 = 2;

/// What a helper does next. Pages are counted in the source's blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// The guest waits for the page at this address, since then.
    Fault(u64, Instant),
    /// Nobody asked for this page yet.
    Load(u64),
}

#[derive(Debug)]
pub struct Ahead {
    known: First,
    state: Mutex<State>,
    more: Condvar,
}

#[derive(Debug)]
struct State {
    /// To be answered: an address, and since when the guest waits for it.
    faults: VecDeque<(u64, Instant)>,
    /// Helpers with nothing to do.
    free: usize,
    /// To be loaded, the next first.
    pages: VecDeque<u64>,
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
                faults: VecDeque::new(),
                free: 0,
                pages: known.ahead().collect(),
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

    /// What to do next; waits for something. `buf` is what the helper reads into: once the guest answers,
    /// one that waits keeps none. `None`: it was stopped.
    pub fn take(&self, buf: &mut Vec<u8>) -> Option<Next> {
        let mut s = self.state();
        loop {
            if s.stopped {
                return None;
            }
            if let Some((addr, since)) = s.faults.pop_front() {
                return Some(Next::Fault(addr, since));
            }
            if let Some(p) = s.pages.pop_front() {
                return Some(Next::Load(p));
            }
            if s.settled {
                *buf = Vec::new();
            }
            s.free += 1;
            s = self.more.wait(s).unwrap_or_else(PoisonError::into_inner);
            s.free -= 1;
        }
    }

    /// The guest waits for the page at `addr`, since `since`.
    pub fn fault(&self, addr: u64, since: Instant) {
        self.state().faults.push_back((addr, since));
        self.more.notify_one();
    }

    /// A fault that no helper is free for.
    pub fn left_over(&self) -> Option<(u64, Instant)> {
        let mut s = self.state();
        (s.faults.len() > s.free).then(|| s.faults.pop_front())?
    }

    /// The guest asked for `page`, which nobody had loaded.
    pub fn asked(&self, page: u64) {
        let mut s = self.state();
        if self.known.is_unknown() && !s.settled && !s.stopped {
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
        if self.known.is_unknown() {
            s.pages.clear();
        }
        self.more.notify_all();
    }

    /// No page is loaded any more, not even one a thread took already.
    fn stop(&self) {
        self.state().stopped = true;
        self.more.notify_all();
    }

    /// Helpers that wait for something to do.
    #[cfg(test)]
    pub fn free(&self) -> usize {
        self.state().free
    }

    pub fn stopped(&self) -> bool {
        self.state().stopped
    }

    /// What the guest's next wake begins with, once this one answered.
    pub fn learned(&self) -> Option<First> {
        let s = self.state();
        (s.settled && !s.given.is_empty()).then(|| self.known.next(s.given.clone()))
    }
}

/// Stops it when dropped, so in a panic too: the threads that wait for something to do would never end.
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

    /// What is there to be done now.
    fn all(a: &Ahead) -> Vec<Next> {
        let n = |s: MutexGuard<'_, State>| s.faults.len() + s.pages.len();
        (0..n(a.state()))
            .filter_map(|_| a.take(&mut Vec::new()))
            .collect()
    }

    fn wait_for(a: &Ahead, cond: impl Fn(&State) -> bool) {
        while !cond(&a.state()) {
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_known_guests_pages_come_in_its_order_whatever_it_asks_for() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![19, 1, 1006, 17, 4]));
        a.asked(300);
        assert_eq!(a.learned(), None, "it hasn't answered");
        assert_eq!(a.take(&mut Vec::new()), Some(Next::Load(19)));
        a.given(19);
        a.given(300);
        a.settle();
        a.given(7);
        // 1 and 17 are left out this time.
        let rest = [Next::Load(1006), Next::Load(4)];
        assert_eq!(all(&a), rest, "it is still loaded");
        assert!(!a.stopped(), "the guest may wait for the last one");
        let l = a.learned().unwrap();
        assert_eq!(l, First::unknown(PAGE).next(vec![]).next(vec![19, 300]));
    }

    #[test]
    fn an_unknown_guests_faults_bring_the_next_pages_until_it_answers() {
        let a = Ahead::new(First::unknown(PAGE));
        a.asked(15);
        assert_eq!(all(&a), [Next::Load(16), Next::Load(17)]);
        a.given(15);
        std::thread::scope(|s| {
            let waits = s.spawn(|| [a.take(&mut Vec::new()), a.take(&mut Vec::new())]);
            wait_for(&a, |s| s.free == 1);
            a.asked(40);
            let next = [41, 42].map(|p| Some(Next::Load(p)));
            assert_eq!(waits.join().unwrap(), next);
        });
        a.asked(50);
        a.settle();
        a.asked(60);
        assert_eq!(all(&a), []);
        assert_eq!(a.learned(), Some(First::unknown(PAGE).next(vec![15])));
    }

    #[test]
    fn faults_go_to_free_helpers_before_any_page_and_the_others_are_left_over() {
        let a = Ahead::new(First::unknown(PAGE));
        let t = Instant::now();
        a.fault(6, t);
        assert_eq!(
            (a.left_over(), a.left_over()),
            (Some((6, t)), None),
            "no helper at all"
        );
        std::thread::scope(|s| {
            let helper = s.spawn(|| a.take(&mut Vec::new()));
            wait_for(&a, |s| s.free == 1);
            a.state().pages.push_back(3);
            a.fault(7, t);
            assert_eq!(a.left_over(), None, "it is the helper's");
            assert_eq!(helper.join().unwrap(), Some(Next::Fault(7, t)));
        });
        a.fault(8, t);
        assert_eq!(all(&a), [Next::Fault(8, t), Next::Load(3)]);
    }

    #[test]
    fn once_the_guest_answers_a_helper_that_waits_keeps_no_buffer() {
        let a = Ahead::new(First::unknown(PAGE));
        a.settle();
        std::thread::scope(|s| {
            let helper = s.spawn(|| {
                let mut buf = vec![1u8; 9];
                (a.take(&mut buf), buf.capacity())
            });
            wait_for(&a, |s| s.free == 1);
            drop(StopOnDrop(&a));
            assert_eq!(helper.join().unwrap(), (None, 0));
        });
    }

    #[test]
    fn a_stop_ends_it_at_once() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![2, 3]));
        assert!(!a.stopped());
        drop(StopOnDrop(&a));
        assert!(a.stopped());
        assert_eq!(a.take(&mut Vec::new()), None);
        a.settle();
        assert_eq!(a.learned(), None, "nothing was learned");
    }
}
