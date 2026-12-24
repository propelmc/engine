//! What a waking guest's memory is loaded with before the guest asks for it: the pages it asked for on
//! its last wake ([`First`]), in that order, by helping threads beside the one that reads its faults (as
//! many at once as the source wants: [`PageSource::helpers`](crate::pagesource::PageSource::helpers)). A
//! guest that never woke before has no such list: there each fault brings the [`NEXT`] pages after it too,
//! until the guest answers. That saves half of its waits, and three in four of those pages are asked for.
//! Not from a hot file ([`PageSource::brings`](crate::pagesource::PageSource::brings)).
//!
//! **Faults come first,** from an object store. A guest asks for several pages at once, and one thread that
//! answers in turn has them wait for each other: 28 ms on a wake, where a page took 7. So whichever helper is
//! free takes a fault before any page nobody asked for, and one helper takes nothing but faults: it is free
//! for one while all others load. Those that no helper is free for are left to the thread that reads them. As
//! it reads no others meanwhile, it is the last to be asked: only once two of the guest's faults are being
//! answered can a third have to wait, and only ever for one of those, never for pages that are loaded ahead.
//! From the local disk that thread answers them all: a page is there within 2 ms, and where all CPUs are busy
//! it takes longer than it saves until another thread runs.
//!
//! **Not more at once than the source can take.** Faults that are answered at once make each other wait just
//! as pages loaded ahead do, where one is all there is room for. So the source's number of helpers holds for
//! both: that many pages ahead, and that many faults and one more. Without helpers it is one after the other.
//!
//! **A helper that nothing can come for any more ends,** as a server runs for days and wakes for a second. From
//! the local disk that is once the list is loaded or the guest answers. From an object store a few stay
//! ([`STAY`]): the guest goes on asking for what nobody loaded, now and then for several pages at once.

use crate::first::First;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a thread with nothing to load keeps the memory it loaded into (2 MiB).
pub const IDLE: Duration = Duration::from_secs(1);
/// The pages after one asked for that come with it, for a guest nothing is known about, where a wait costs
/// more than a page nobody needs ([`PageSource::brings`](crate::pagesource::PageSource::brings)).
pub const NEXT: u64 = 2;
/// The helpers that stay for the faults of a guest that answered.
const STAY: usize = 4;
/// The number of a helper that loads nothing ahead, so that it is free for a fault while all others do.
pub const FAULTS_ONLY: usize = usize::MAX;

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
    /// How many pages come with one asked for, if that is unknown.
    next: u64,
    /// Whether helpers take faults, too.
    faults: bool,
    state: Mutex<State>,
    more: Condvar,
}

#[derive(Debug)]
struct State {
    /// To be answered: an address, and since when the guest waits for it.
    faults: VecDeque<(u64, Instant)>,
    /// How many are being answered.
    answering: usize,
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

impl State {
    /// The next fault to be answered, unless as many are as may be at once.
    fn fault(&mut self, helpers: usize) -> Option<(u64, Instant)> {
        if self.answering > helpers {
            return None;
        }
        let next = self.faults.pop_front()?;
        self.answering += 1;
        Some(next)
    }
}

impl Ahead {
    /// `next`: how many pages come with one asked for, if that is unknown. `faults`: helpers are given some
    /// of them ([`Ahead::fault`]).
    pub fn new(known: First, next: u64, faults: bool) -> Ahead {
        Ahead {
            faults,
            state: Mutex::new(State {
                faults: VecDeque::new(),
                answering: 0,
                free: 0,
                pages: known.ahead().collect(),
                given: Vec::new(),
                settled: false,
                stopped: false,
            }),
            more: Condvar::new(),
            known,
            next,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What helper number `k` (or [`FAULTS_ONLY`]) does next; waits for something. `helpers`: how many the
    /// source wants by now, asked before each. `buf` is what it reads into: one that waits for [`IDLE`] keeps
    /// none. `None`: it isn't needed any more, or was stopped. [`Ahead::answered`] has to follow each fault.
    pub fn take(&self, buf: &mut Vec<u8>, k: usize, helpers: impl Fn() -> usize) -> Option<Next> {
        let mut s = self.state();
        loop {
            if s.stopped {
                return None;
            }
            if !s.faults.is_empty() || !s.pages.is_empty() {
                let helpers = helpers();
                if let Some((addr, since)) = s.fault(helpers) {
                    return Some(Next::Fault(addr, since));
                }
                if k < helpers
                    && let Some(page) = s.pages.pop_front()
                {
                    return Some(Next::Load(page));
                }
            }
            // Nothing for this one, and pages that are there are for others. More of them come only for a guest
            // that nothing is known about, until it answers, and only if a fault brings any.
            let over = match self.faults {
                true => s.settled && s.free >= STAY,
                false => s.settled || self.next == 0 || !s.pages.is_empty() || !self.known.is_unknown(),
            };
            if over {
                return None;
            }
            s.free += 1;
            s = if buf.capacity() == 0 {
                self.more.wait(s).unwrap_or_else(PoisonError::into_inner)
            } else {
                let waited = self.more.wait_timeout(s, IDLE);
                let (s, waited) = waited.unwrap_or_else(PoisonError::into_inner);
                if waited.timed_out() {
                    *buf = Vec::new();
                }
                s
            };
            s.free -= 1;
        }
    }

    /// The guest waits for the page at `addr`, since `since`.
    pub fn fault(&self, addr: u64, since: Instant) {
        self.state().faults.push_back((addr, since));
        self.more.notify_one();
    }

    /// A fault that no helper is free for, if another one may be answered now. [`Ahead::answered`] has to
    /// follow.
    pub fn left_over(&self, helpers: usize) -> Option<(u64, Instant)> {
        let mut s = self.state();
        if s.faults.len() <= s.free {
            return None;
        }
        s.fault(helpers)
    }

    /// A fault that was taken is answered, so another one may be.
    pub fn answered(&self) {
        let mut s = self.state();
        s.answering -= 1;
        if !s.faults.is_empty() {
            self.more.notify_one();
        }
    }

    /// The guest asked for `page`, which nobody had loaded.
    pub fn asked(&self, page: u64) {
        let mut s = self.state();
        if self.known.is_unknown() && !s.settled && !s.stopped {
            s.pages.extend(page + 1..=page + self.next);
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
    pub fn stop(&self) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::forward::testutil::wait_until;

    const PAGE: u64 = 2 << 20;

    /// What a helper that loads ahead is given next.
    fn take(a: &Ahead) -> Option<Next> {
        a.take(&mut Vec::new(), 0, || 3)
    }

    /// What is there to be done now.
    fn all(a: &Ahead) -> Vec<Next> {
        let n = |s: MutexGuard<'_, State>| s.faults.len() + s.pages.len();
        (0..n(a.state())).filter_map(|_| take(a)).collect()
    }

    #[test]
    fn a_known_guests_pages_come_in_its_order_whatever_it_asks_for() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![19, 1, 1006, 17, 4]), NEXT, true);
        a.asked(300);
        assert_eq!(a.learned(), None, "it hasn't answered");
        assert_eq!(take(&a), Some(Next::Load(19)));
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
        let a = Ahead::new(First::unknown(PAGE), NEXT, true);
        a.asked(15);
        assert_eq!(all(&a), [Next::Load(16), Next::Load(17)]);
        a.given(15);
        std::thread::scope(|s| {
            let waits = s.spawn(|| [take(&a), take(&a)]);
            wait_until(|| a.free() == 1);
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
        let a = Ahead::new(First::unknown(PAGE), NEXT, true);
        let t = Instant::now();
        a.fault(6, t);
        assert_eq!(
            (a.left_over(3), a.left_over(3)),
            (Some((6, t)), None),
            "no helper at all"
        );
        std::thread::scope(|s| {
            let helper = s.spawn(|| take(&a));
            wait_until(|| a.free() == 1);
            a.state().pages.push_back(3);
            a.fault(7, t);
            assert_eq!(a.left_over(3), None, "it is the helper's");
            assert_eq!(helper.join().unwrap(), Some(Next::Fault(7, t)));
        });
        a.fault(8, t);
        assert_eq!(all(&a), [Next::Fault(8, t), Next::Load(3)]);
    }

    #[test]
    fn a_helper_that_is_to_load_nothing_ahead_still_takes_faults() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![2, 3]), NEXT, true);
        let t = Instant::now();
        std::thread::scope(|s| {
            let faults_only = s.spawn(|| a.take(&mut Vec::new(), FAULTS_ONLY, || 3));
            wait_until(|| a.free() == 1);
            assert_eq!(take(&a), Some(Next::Load(2)), "that is for the others");
            a.fault(9, t);
            assert_eq!(a.left_over(3), None, "it is free for it");
            assert_eq!(faults_only.join().unwrap(), Some(Next::Fault(9, t)));
        });
        // Asked before each: one that loaded so far may be one too many by now.
        let wanted = std::cell::Cell::new(16);
        let next = || a.take(&mut Vec::new(), 1, || wanted.replace(1));
        assert_eq!(next(), Some(Next::Load(3)));
        a.state().pages.push_back(4);
        a.fault(9, t);
        assert_eq!(next(), Some(Next::Fault(9, t)));
    }

    #[test]
    fn as_many_faults_as_helpers_and_one_more_are_answered_at_once() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![2]), NEXT, true);
        let t = Instant::now();
        (1..=4).for_each(|n| a.fault(n, t));
        let left_over = |helpers| a.left_over(helpers).map(|(addr, _)| addr);
        assert_eq!(
            [left_over(1), left_over(1), left_over(1)],
            [Some(1), Some(2), None]
        );
        a.answered();
        assert_eq!([left_over(1), left_over(1)], [Some(3), None]);
        // Fewer by now: one after the other.
        a.answered();
        assert_eq!(left_over(0), None);
        std::thread::scope(|s| {
            // A helper waits for its turn, whoever ends the one before it, and loads nothing ahead.
            let helper = s.spawn(|| a.take(&mut Vec::new(), 0, || 0));
            wait_until(|| a.free() == 1);
            a.answered();
            assert_eq!(helper.join().unwrap(), Some(Next::Fault(4, t)));
        });
    }

    #[test]
    fn a_helper_gives_its_buffer_back_once_it_has_waited_a_while() {
        let a = Ahead::new(First::unknown(PAGE), NEXT, true);
        let t = Instant::now();
        std::thread::scope(|s| {
            let helper = s.spawn(|| {
                let mut buf = vec![1u8; 9];
                let first = a.take(&mut buf, 0, || 3);
                let kept = buf.capacity();
                (first, kept, a.take(&mut buf, 0, || 3), buf.capacity())
            });
            wait_until(|| a.free() == 1);
            a.fault(5, t);
            // Between one page and the next it is kept.
            while t.elapsed() < IDLE + Duration::from_millis(500) {
                std::thread::sleep(Duration::from_millis(10));
            }
            a.stop();
            assert_eq!(helper.join().unwrap(), (Some(Next::Fault(5, t)), 9, None, 0));
        });
    }

    /// Of a guest whose pages come from the local disk, which gives them no faults.
    #[test]
    fn helpers_end_once_there_is_nothing_to_load_ahead_and_never_will_be() {
        let known = First::unknown(PAGE).next(vec![2, 3]);
        let a = Ahead::new(known.clone(), NEXT, false);
        assert_eq!(
            [take(&a), take(&a), take(&a)],
            [Some(Next::Load(2)), Some(Next::Load(3)), None]
        );
        // One that is to load no more, whoever does the rest.
        let a = Ahead::new(known, NEXT, false);
        assert_eq!(a.take(&mut Vec::new(), FAULTS_ONLY, || 3), None);

        // Nothing yet, nor will the guest bring any.
        assert_eq!(take(&Ahead::new(First::unknown(PAGE), 0, false)), None);

        // Nothing yet, but whatever the guest asks for next brings more, until it answers.
        let a = Ahead::new(First::unknown(PAGE), NEXT, false);
        std::thread::scope(|s| {
            let helper = s.spawn(|| [take(&a), take(&a), take(&a)]);
            wait_until(|| a.free() == 1);
            a.asked(7);
            wait_until(|| a.free() == 1 && a.state().pages.is_empty());
            a.settle();
            let next = [Some(Next::Load(8)), Some(Next::Load(9)), None];
            assert_eq!(helper.join().unwrap(), next);
        });
        assert_eq!(take(&a), None);
    }

    #[test]
    fn a_few_helpers_stay_for_the_faults_of_a_guest_that_answered() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![2]), NEXT, true);
        let help = || {
            let mut did = Vec::new();
            while let Some(next) = take(&a) {
                did.push(next);
                if let Next::Fault(..) = next {
                    a.answered();
                }
            }
            did
        };
        std::thread::scope(|s| {
            let helpers: Vec<_> = (0..STAY + 3).map(|_| s.spawn(help)).collect();
            // All of them until then, though there is nothing left to load.
            wait_until(|| a.free() == STAY + 3);
            a.settle();
            wait_until(|| helpers.iter().filter(|h| h.is_finished()).count() == 3);
            assert_eq!((a.free(), take(&a)), (STAY, None));
            let t = Instant::now();
            a.fault(9, t);
            assert_eq!(a.left_over(3), None, "one of them is free for it");
            wait_until(|| a.free() == STAY && a.state().faults.is_empty());
            a.stop();
            let did: Vec<_> = helpers.into_iter().flat_map(|h| h.join().unwrap()).collect();
            assert!(did.len() == 2 && did.contains(&Next::Load(2)), "{did:?}");
            assert!(did.contains(&Next::Fault(9, t)), "{did:?}");
        });
    }

    #[test]
    fn a_stop_ends_it_at_once() {
        let a = Ahead::new(First::unknown(PAGE).next(vec![2, 3]), NEXT, true);
        assert!(!a.stopped());
        a.stop();
        assert!(a.stopped());
        assert_eq!(take(&a), None);
        a.settle();
        assert_eq!(a.learned(), None, "nothing was learned");
    }
}
