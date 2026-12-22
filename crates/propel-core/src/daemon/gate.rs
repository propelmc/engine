//! The daemon's capacity gate (spec §3.3): admissions run one at a time, in FIFO order, but for
//! a finished build's hot tier (below).
//!
//! A spawn takes a [`Turn`] before it admits (instance cap, slot, hugepages or RAM) and gives it
//! back right after, so the restore itself runs in parallel with other spawns. A build takes one
//! for each of its RAM admissions, the bake VM's and the snapshot VM's ([`BuildAdmission`]), so
//! its resolve, downloads and packing run beside everything else, and one deadline from the
//! request's arrival (`wait_capacity_ms`) bounds both waits. A turn whose admission is refused
//! for capacity:
//!
//! - fails at once when the request has no deadline (`wait_capacity_ms: 0`: HTTP 503 + `Retry-After`,
//!   CLI exit 7);
//! - otherwise stays at the head of the queue and retries after every release ([`Gate::released`]),
//!   and every [`RETRY_EVERY`], until it fits or its deadline passes. While it waits, a request
//!   without a deadline fails fast (it would only ever queue behind a waiter that is already
//!   short), and a later request with a deadline queues behind it: capacity goes to waiters in
//!   arrival order.
//!
//! A request refused while others wait is told what the first blocked turn ahead of it is short
//! of (`resource`, `unit`, `need`, `available` of its last refusal), not that it is short itself.
//! A request that starts to wait can be told what for ([`Wait`]: a build streams it as one
//! progress line), outside the gate's lock.
//!
//! **A request waiting for its turn holds nothing the head of the queue needs:** the head waits
//! for capacity that only a release frees, and nothing behind it moves until the head does. So a
//! waiter holds no room (one that does takes an [`Order::WithRoom`] turn) and pins no
//! hot tier: a spawn's plan lets its pin go once its instances are launched, waking a blocked
//! head ([`Gate::released`]), and an instance pins the tier again only under its turn
//! (`snapshots::pin_hot`), its record `queued` until then (`instance::hot_users_in`). A build
//! holds no room between its two admissions (the bake VM's goes with it), and room it held wakes
//! a blocked head as it goes.
//!
//! **A finished build's hot tier takes no turn** ([`Gate::insist`]): it takes over its snapshot
//! VM's room, so it normally fits at once, and the build holds that room and its dump, which
//! whoever is ahead of it might be waiting for. Refused all the same, it asks again whatever
//! the queue does, and only an [`Order::WithRoom`] turn admits until it has its room.
//!
//! A `reset` takes an [`Order::WithRoom`] turn before it kills the old instance, and holds it
//! until the new instance is admitted: what the kill frees can't go to anyone else.

use crate::snapshots::hot::{Hold, HotFile};
use crate::{PropelError, Result};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often a waiting turn checks for a stop ([`crate::boot::stop_requested`]).
const STOP_POLL: Duration = Duration::from_millis(50);
/// How often a blocked head asks again without a release: RAM also comes back from what the gate
/// doesn't see (a build's packing, a download, the OS).
const RETRY_EVERY: Duration = Duration::from_secs(1);
/// The least a build that may wait at all waits for its hot tier's room, its deadline near or
/// past: the boot is done by then, and a refusal throws it away.
const HOT_WAIT_MIN: Duration = Duration::from_secs(15);
/// What one that may not wait gets: a VM just ended (another build's) is counted twice until its
/// RAM is back, its room promised whole for the hot tier that follows it.
const HOT_SETTLE: Duration = Duration::from_secs(2);

/// Where a turn queues, and whom it lets go first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Order {
    /// It admits into room already held for it (a reset's or a checkpoint's successor): ahead of
    /// everyone, since what it holds may be what they wait for.
    WithRoom,
    /// Ahead of the queue, for new room: a checkpoint (its players wait), a restore tried again.
    /// A finished build's hot tier still goes first.
    First,
    /// In arrival order.
    Queued,
}

#[derive(Debug, Default)]
struct State {
    next: u64,
    /// Tickets in turn order ([`Order`], then arrival); the front one may admit once `busy` is clear.
    queue: VecDeque<(u64, Order)>,
    /// A turn is admitting now.
    busy: bool,
    /// Turns waiting for capacity (their last admission was refused). Usually the head; one of
    /// an earlier [`Order`] may queue in front of it meanwhile, and may itself wait.
    blocked: u32,
    /// Tickets of those asking without a turn ([`Gate::insist`]), oldest first; `blocked` counts them too.
    insisting: Vec<u64>,
    /// Bumped on every release: a blocked head retries only after one.
    epoch: u64,
    /// Each blocked turn's last refusal, by ticket: what a request failing while queued behind
    /// the first of them is told it waits for.
    short: BTreeMap<u64, PropelError>,
    /// Shutting down: every waiter fails.
    closed: bool,
}

impl State {
    /// Blocked turn `ticket` retries or leaves, taking its shortfall with it.
    fn unblock(&mut self, ticket: u64) {
        self.blocked -= 1;
        self.short.remove(&ticket);
    }

    /// Takes a ticket and queues it: behind its own [`Order`] when that is [`Order::Queued`],
    /// else in front of it.
    fn enqueue(&mut self, order: Order) -> u64 {
        let ticket = self.next;
        self.next += 1;
        let at = match order {
            Order::Queued => None,
            _ => self.queue.iter().position(|&(_, o)| o >= order),
        };
        self.queue.insert(at.unwrap_or(self.queue.len()), (ticket, order));
        ticket
    }

    fn leave(&mut self, ticket: u64) {
        self.queue.retain(|&(t, _)| t != ticket);
    }

    /// Those asking without a turn whom a turn of `order` lets go first.
    fn insisting_before(&self, order: Order) -> &[u64] {
        match order {
            Order::WithRoom => &[],
            _ => &self.insisting,
        }
    }

    /// Whether turn `ticket` may admit now.
    fn may_admit(&self, ticket: u64, order: Order) -> bool {
        self.queue.front().is_some_and(|&(t, _)| t == ticket)
            && !self.busy
            && self.insisting_before(order).is_empty()
    }

    /// Whether a turn of `order` waits for someone who waits for capacity: one that may not wait
    /// is refused then (it waits for a turn that is only busy).
    fn behind_blocked(&self, order: Order) -> bool {
        match order {
            Order::Queued => self.blocked > 0,
            _ => !self.insisting_before(order).is_empty(),
        }
    }

    /// The refusal of the first one blocked ahead of turn `ticket` (of anyone, for a ticket not
    /// handed out yet): what it waits for behind them.
    fn ahead_of(&self, ticket: u64, order: Order) -> Option<&PropelError> {
        let queued = self.queue.iter().map(|(t, _)| t).take_while(|&&t| t != ticket);
        self.insisting_before(order)
            .iter()
            .chain(queued)
            .find_map(|t| self.short.get(t))
    }

    /// Requests waiting, or admitting.
    fn waiting(&self) -> usize {
        self.queue.len() + self.insisting.len()
    }
}

#[derive(Debug, Default)]
pub struct Gate {
    state: Mutex<State>,
    cv: Condvar,
}

/// A request refused while queued (`why`): the shortfall of the blocked turn ahead of it when
/// there is one (`ahead`, its refusal), else a turn it never got (`instances`: 1 needed, 0
/// available).
fn exhausted(why: &str, ahead: Option<&PropelError>) -> PropelError {
    let (resource, unit, need, available) = match ahead {
        Some(PropelError::CapacityExhausted {
            resource,
            unit,
            need,
            available,
            ..
        }) => (
            crate::error::noted(
                resource,
                format_args!("{why}; the request ahead of it waits for this"),
            ),
            unit.clone(),
            *need,
            *available,
        ),
        _ => (format!("capacity: {why}"), "instances".to_owned(), 1, 0),
    };
    PropelError::CapacityExhausted {
        unit,
        resource,
        need,
        available,
        retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
    }
}

fn shutting_down() -> PropelError {
    PropelError::DaemonUnreachable {
        host: "this daemon".into(),
        message: "it is shutting down".into(),
    }
}

/// A waiter whose operation was stopped while it queued.
fn stopped() -> PropelError {
    crate::boot::stopped("while queued for capacity")
}

fn is_capacity(e: &PropelError) -> bool {
    e.code() == propel_proto::ErrorCode::CapacityExhausted
}

/// When a request asking to wait `wait_ms` for capacity gives up: none for `0` (refused at
/// once), else that long after now (at most [`FOREVER`]: a wait the clock can't count never ends).
pub fn deadline(wait_ms: u64) -> Option<Instant> {
    (wait_ms > 0).then(|| Instant::now() + Duration::from_millis(wait_ms).min(FOREVER))
}

/// A deadline no request reaches (~136 years).
const FOREVER: Duration = Duration::from_secs(u32::MAX as u64);

/// What a request that starts to wait in the gate waits for ([`Gate::queue`],
/// [`Turn::admit_or_wait`]).
#[derive(Debug, Clone, Copy)]
enum Wait<'a> {
    /// Queued behind a turn blocked on capacity: that turn's refusal.
    Behind(&'a PropelError),
    /// Its own admission was refused: it waits for a release.
    Short(&'a PropelError),
}

impl Wait<'_> {
    /// One line for people: `waiting for room: needs 4624 MiB, 1280 MiB available`, or
    /// `waiting for room: queued behind a request that needs …`.
    fn line(&self) -> String {
        let (e, behind) = match *self {
            Wait::Behind(e) => (e, "queued behind a request that "),
            Wait::Short(e) => (e, ""),
        };
        match e {
            PropelError::CapacityExhausted {
                unit,
                need,
                available,
                ..
            } => format!(
                "waiting for room: {behind}{}",
                crate::error::shortfall(unit, *need, *available)
            ),
            _ => "waiting for room".to_owned(),
        }
    }
}

impl Gate {
    pub fn new() -> Arc<Gate> {
        Arc::new(Gate::default())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits on the condvar until `deadline` (or forever), returning whether it passed. Wakes
    /// at least every [`STOP_POLL`], so a waiter notices a stop (its instance killed, the daemon
    /// shutting down).
    fn wait<'a>(&self, g: MutexGuard<'a, State>, deadline: Option<Instant>) -> (MutexGuard<'a, State>, bool) {
        let now = Instant::now();
        if deadline.is_some_and(|d| now >= d) {
            return (g, true);
        }
        let slice = deadline.map_or(STOP_POLL, |d| (d - now).min(STOP_POLL));
        let (g, _) = self.cv.wait_timeout(g, slice).unwrap_or_else(|p| p.into_inner());
        (g, deadline.is_some_and(|d| Instant::now() >= d))
    }

    /// Takes a turn, queued by `order`, until `deadline`. Without a deadline it fails with
    /// `capacity_exhausted` as soon as one it waits for is blocked on capacity, whether that was
    /// so when it came or it happened while it queued.
    pub fn turn(self: &Arc<Gate>, deadline: Option<Instant>, order: Order) -> Result<Turn> {
        self.queue(deadline, order, &mut |_| {})
    }

    /// [`Gate::turn`], telling `waiting` (once, outside the lock) when it queues behind a turn
    /// blocked on capacity.
    fn queue(
        self: &Arc<Gate>,
        deadline: Option<Instant>,
        order: Order,
        waiting: &mut dyn FnMut(Wait<'_>),
    ) -> Result<Turn> {
        let mut told = false;
        let mut g = self.lock();
        if g.closed {
            return Err(shutting_down());
        }
        let ticket = g.enqueue(order);
        loop {
            if g.closed {
                g.leave(ticket);
                self.cv.notify_all();
                return Err(shutting_down());
            }
            if g.may_admit(ticket, order) {
                g.busy = true;
                return Ok(Turn {
                    gate: self.clone(),
                    ticket,
                    order,
                    deadline,
                    done: false,
                });
            }
            if deadline.is_none() && g.behind_blocked(order) {
                g.leave(ticket);
                self.cv.notify_all();
                return Err(exhausted(
                    &format!(
                        "{} request(s) are already queued for it: queue behind them with --wait-capacity DUR",
                        g.waiting()
                    ),
                    g.ahead_of(ticket, order),
                ));
            }
            if !told && let Some(e) = g.ahead_of(ticket, order).cloned() {
                told = true;
                drop(g);
                waiting(Wait::Behind(&e));
                g = self.lock();
                continue;
            }
            let (ng, passed) = self.wait(g, deadline);
            g = ng;
            let ready = g.may_admit(ticket, order);
            if !ready && (passed || crate::boot::stop_requested()) {
                let e = if passed {
                    exhausted(
                        "still queued when --wait-capacity ran out",
                        g.ahead_of(ticket, order),
                    )
                } else {
                    stopped()
                };
                g.leave(ticket);
                self.cv.notify_all();
                return Err(e);
            }
        }
    }

    /// Runs `attempt` without a turn, for one that already holds what it admits into: at once, and
    /// refused for capacity again after each release and every [`RETRY_EVERY`], whoever is
    /// queued or blocked, the last time at `deadline`. Meanwhile only [`Order::WithRoom`] turns
    /// admit. `waiting` is told (outside the lock) each time it waits.
    fn insist<T>(
        self: &Arc<Gate>,
        deadline: Instant,
        attempt: &mut dyn FnMut() -> Result<T>,
        waiting: &mut dyn FnMut(Wait<'_>),
    ) -> Result<T> {
        let mut me: Option<Insisting<'_>> = None;
        loop {
            let epoch = self.lock().epoch;
            let last = Instant::now() >= deadline;
            let e = match attempt() {
                Err(e) if is_capacity(&e) && !last => e,
                other => return other,
            };
            let ticket = me.get_or_insert_with(|| Insisting::new(self)).ticket;
            self.lock().short.insert(ticket, e.clone());
            waiting(Wait::Short(&e));
            let refused = Instant::now();
            let mut g = self.lock();
            loop {
                if g.closed {
                    return Err(shutting_down());
                }
                if crate::boot::stop_requested() {
                    return Err(stopped());
                }
                if g.epoch != epoch || refused.elapsed() >= RETRY_EVERY {
                    break;
                }
                let (ng, passed) = self.wait(g, Some(deadline));
                g = ng;
                if passed {
                    break;
                }
            }
        }
    }

    /// Capacity was freed (an instance ended, a slot or hot tier went back, a queued spawn let its
    /// hot tier go, a build's VM went, a disk tier was written): a blocked head retries.
    pub fn released(&self) {
        let mut g = self.lock();
        g.epoch += 1;
        self.cv.notify_all();
    }

    /// Fails every waiter and every later turn (shutdown).
    pub fn close(&self) {
        let mut g = self.lock();
        g.closed = true;
        self.cv.notify_all();
    }

    /// Turns blocked on capacity (tests wait for one to be).
    #[cfg(test)]
    pub(crate) fn blocked(&self) -> u32 {
        self.lock().blocked
    }

    /// Requests (spawns, builds) waiting for a turn or for capacity (`Health.capacity_waiters`).
    pub fn waiters(&self) -> u32 {
        let g = self.lock();
        u32::try_from(g.waiting()).unwrap_or(u32::MAX)
    }
}

/// One blocked without a turn ([`Gate::insist`]), until dropped.
struct Insisting<'a> {
    gate: &'a Gate,
    ticket: u64,
}

impl<'a> Insisting<'a> {
    fn new(gate: &'a Gate) -> Self {
        let mut g = gate.lock();
        let ticket = g.next;
        g.next += 1;
        g.insisting.push(ticket);
        g.blocked += 1;
        Insisting { gate, ticket }
    }
}

impl Drop for Insisting<'_> {
    fn drop(&mut self) {
        let mut g = self.gate.lock();
        g.insisting.retain(|&t| t != self.ticket);
        g.unblock(self.ticket);
        self.gate.cv.notify_all();
    }
}

/// The right to admit, held until dropped (or [`Turn::admit`] returns).
#[derive(Debug)]
pub struct Turn {
    gate: Arc<Gate>,
    ticket: u64,
    order: Order,
    deadline: Option<Instant>,
    done: bool,
}

impl Turn {
    /// Runs `admit` under this turn. A capacity refusal is retried after each release until the
    /// turn's deadline (none: returned at once); anything else is returned as it is. The turn
    /// ends either way.
    pub fn admit<T>(self, admit: impl FnMut() -> Result<T>) -> Result<T> {
        self.admit_or_wait(admit, &mut |_| {})
    }

    /// [`Turn::admit`], telling `waiting` (outside the lock) each time a refusal makes it wait.
    fn admit_or_wait<T>(
        mut self,
        mut admit: impl FnMut() -> Result<T>,
        waiting: &mut dyn FnMut(Wait<'_>),
    ) -> Result<T> {
        loop {
            let epoch = self.gate.lock().epoch;
            let r = admit();
            match r {
                Err(e) if is_capacity(&e) && self.deadline.is_some_and(|d| Instant::now() < d) => {
                    self.wait_release(epoch, e, waiting)?;
                }
                other => return other,
            }
        }
    }

    /// Lets go of `busy` while blocked (one of an earlier order may admit meanwhile), tells `waiting`,
    /// and waits for a release after `epoch` (or [`RETRY_EVERY`]), then for the turn again. `last`
    /// is the refusal to return if the deadline passes first.
    fn wait_release(
        &mut self,
        epoch: u64,
        last: PropelError,
        waiting: &mut dyn FnMut(Wait<'_>),
    ) -> Result<()> {
        let gate = self.gate.clone();
        let mut g = gate.lock();
        g.busy = false;
        // Blocked for the whole wait, even while another turn stands in front of it: a
        // request without a deadline must still fail fast rather than queue behind it.
        g.blocked += 1;
        g.short.insert(self.ticket, last.clone());
        gate.cv.notify_all();
        // Not under the lock: telling may block (a stream's client reading slowly).
        drop(g);
        waiting(Wait::Short(&last));
        let refused = Instant::now();
        let mut g = gate.lock();
        loop {
            let mine = g.may_admit(self.ticket, self.order);
            if !g.closed && mine && (g.epoch != epoch || refused.elapsed() >= RETRY_EVERY) {
                g.busy = true;
                g.unblock(self.ticket);
                return Ok(());
            }
            let passed = if g.closed {
                true
            } else {
                let (ng, passed) = gate.wait(g, self.deadline);
                g = ng;
                passed
            };
            let stop = crate::boot::stop_requested();
            if passed || stop {
                // Out of the queue without touching `busy`, which isn't ours now.
                self.done = true;
                g.unblock(self.ticket);
                g.leave(self.ticket);
                gate.cv.notify_all();
                return Err(if g.closed {
                    shutting_down()
                } else if stop && !passed {
                    stopped()
                } else {
                    last
                });
            }
        }
    }

    fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let mut g = self.gate.lock();
        g.leave(self.ticket);
        g.busy = false;
        self.gate.cv.notify_all();
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.finish();
    }
}

/// A build's RAM admissions through the gate ([`crate::build::Admission`]): each takes a turn
/// and, refused for room, waits for a release until `deadline`, one deadline for both of a
/// build's admissions (none: refused at once, also when it would queue behind a blocked turn).
/// `waiting` is told once, the first time it waits. The room it admits wakes blocked turns as
/// it goes.
#[derive(Debug, Clone)]
pub struct BuildAdmission {
    pub gate: Arc<Gate>,
    pub deadline: Option<Instant>,
}

/// Wakes the gate's blocked turns when dropped: room a build held went back.
struct Released(Arc<Gate>);

impl Drop for Released {
    fn drop(&mut self) {
        self.0.released();
    }
}

/// `waiting` told the first time only, as a line for people.
fn once(waiting: &mut dyn FnMut(String)) -> impl FnMut(Wait<'_>) {
    let mut told = false;
    move |w| {
        if !told {
            told = true;
            waiting(w.line());
        }
    }
}

impl crate::build::Admission for BuildAdmission {
    fn admit(
        &self,
        room: &mut dyn FnMut() -> Result<Vec<Hold>>,
        waiting: &mut dyn FnMut(String),
    ) -> Result<Vec<Hold>> {
        let mut tell = once(waiting);
        // A deadline that passed while the build resolved, packed or baked: no wait left, but a
        // turn that is only busy is still waited for, as without one.
        let deadline = self.deadline.filter(|&d| Instant::now() < d);
        let holds = self
            .gate
            .queue(deadline, Order::Queued, &mut tell)?
            .admit_or_wait(room, &mut tell)?;
        // The room first, then the wake-up.
        Ok(holds
            .into_iter()
            .map(|h| h.then(Released(self.gate.clone())))
            .collect())
    }

    /// Without a turn ([`Gate::insist`]), and for a while past the deadline.
    fn hot(
        &self,
        create: &mut dyn FnMut() -> Result<HotFile>,
        waiting: &mut dyn FnMut(String),
    ) -> Result<HotFile> {
        let now = Instant::now();
        let until = self
            .deadline
            .map_or(now + HOT_SETTLE, |d| d.max(now + HOT_WAIT_MIN));
        self.gate.insist(until, create, &mut once(waiting))
    }
}

#[cfg(test)]
mod tests;
