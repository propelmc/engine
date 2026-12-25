use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// A pool of `n` units: admission takes one or fails for capacity. `tries` counts the attempts.
struct Units {
    n: AtomicU32,
    tries: AtomicU32,
}

impl Units {
    fn new(n: u32) -> Arc<Units> {
        Arc::new(Units {
            n: AtomicU32::new(n),
            tries: AtomicU32::new(0),
        })
    }
    fn take(&self) -> Result<()> {
        self.tries.fetch_add(1, Ordering::SeqCst);
        self.n
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
            .map(drop)
            .map_err(|_| short())
    }
    fn give(&self, gate: &Gate) {
        self.n.fetch_add(1, Ordering::SeqCst);
        gate.released();
    }
    fn tries(&self) -> u32 {
        self.tries.load(Ordering::SeqCst)
    }
}

/// A refusal as an admission words it: 1024 pages short.
fn short() -> PropelError {
    PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: "2 MiB hugepages".into(),
        need: 1024,
        available: 300,
        retry_after_s: 2,
    }
}

fn code(r: &Result<()>) -> Option<propel_proto::ErrorCode> {
    r.as_ref().err().map(PropelError::code)
}

/// Waits until `cond` holds (a thread reached its wait).
fn until(cond: impl Fn() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(5), "timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn turns_admit_one_at_a_time_and_refusals_without_a_deadline_fail_at_once() {
    let g = Gate::new();
    let u = Units::new(1);
    g.turn(None, Order::Queued).unwrap().admit(|| u.take()).unwrap();
    assert_eq!(g.waiters(), 0, "a finished turn leaves the queue");
    let t = Instant::now();
    let r = g.turn(None, Order::Queued).unwrap().admit(|| u.take());
    assert_eq!(code(&r), Some(propel_proto::ErrorCode::CapacityExhausted));
    assert!(t.elapsed() < Duration::from_millis(100));
    // Other errors pass through, deadline or not.
    let r: Result<()> = g
        .turn(deadline(1000), Order::Queued)
        .unwrap()
        .admit(|| Err(PropelError::Internal("boom".into())));
    assert_eq!(code(&r), Some(propel_proto::ErrorCode::Internal));
    assert_eq!(g.waiters(), 0);
}

#[test]
fn a_blocked_head_retries_after_a_release_and_others_queue_or_fail_fast() {
    let g = Gate::new();
    let u = Units::new(0);
    let order = Arc::new(Mutex::new(Vec::new()));
    // The head: waits for capacity.
    let head = {
        let (g, u, order) = (g.clone(), u.clone(), order.clone());
        std::thread::spawn(move || {
            let r = g.turn(deadline(5000), Order::Queued).unwrap().admit(|| u.take());
            order.lock().unwrap().push("head");
            r
        })
    };
    until(|| g.lock().blocked == 1);
    // No deadline while the head is blocked: refused at once, without queueing.
    let e = g.turn(None, Order::Queued).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert!(e.to_string().contains("already queued"), "{e}");
    // With a deadline: queued behind the head.
    let second = {
        let (g, u, order) = (g.clone(), u.clone(), order.clone());
        std::thread::spawn(move || {
            let r = g.turn(deadline(5000), Order::Queued).unwrap().admit(|| u.take());
            order.lock().unwrap().push("second");
            r
        })
    };
    until(|| g.waiters() == 2);
    // One unit: the head (first in line) gets it, then the second still waits.
    u.give(&g);
    head.join().unwrap().unwrap();
    until(|| g.lock().blocked == 1 && g.waiters() == 1);
    u.give(&g);
    second.join().unwrap().unwrap();
    assert_eq!(*order.lock().unwrap(), ["head", "second"]);
    assert_eq!(g.waiters(), 0);
    assert!(g.lock().blocked == 0 && !g.lock().busy);
}

#[test]
fn a_first_turn_admits_ahead_of_a_blocked_head() {
    let g = Gate::new();
    let u = Units::new(0);
    let head = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || g.turn(deadline(5000), Order::Queued).unwrap().admit(|| u.take()))
    };
    until(|| g.lock().blocked == 1);
    // Its turn first: it frees a unit and takes it back under the same turn.
    let t = g.turn(None, Order::First).unwrap();
    // The head is still waiting behind it: a request without a deadline fails fast rather
    // than queue behind both.
    let e = g.turn(None, Order::Queued).unwrap_err();
    assert!(e.to_string().contains("already queued"), "{e}");
    u.give(&g);
    t.admit(|| u.take()).unwrap();
    // The head is still blocked: nothing was left for it.
    until(|| g.lock().blocked == 1 && !g.lock().busy);
    u.give(&g);
    head.join().unwrap().unwrap();
}

#[test]
fn deadlines_end_the_wait_whether_blocked_or_queued() {
    let g = Gate::new();
    let u = Units::new(0);
    let t = Instant::now();
    let r = g.turn(deadline(60), Order::Queued).unwrap().admit(|| u.take());
    assert_eq!(code(&r), Some(propel_proto::ErrorCode::CapacityExhausted));
    assert!(t.elapsed() >= Duration::from_millis(60));
    assert_eq!(g.waiters(), 0);
    assert_eq!(g.lock().blocked, 0);

    // Queued behind a busy turn past its deadline.
    let held = g.turn(None, Order::Queued).unwrap();
    let e = g.turn(deadline(30), Order::Queued).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert!(e.to_string().contains("still queued"), "{e}");
    drop(held);
    assert_eq!(g.waiters(), 0);
    // A release during the attempt is not missed: the retry is immediate.
    let u2 = Units::new(0);
    let tries = AtomicU32::new(0);
    g.turn(deadline(5000), Order::Queued)
        .unwrap()
        .admit(|| {
            if tries.fetch_add(1, Ordering::SeqCst) == 0 {
                u2.give(&g);
                return Err(short());
            }
            u2.take()
        })
        .unwrap();
}

#[test]
fn closing_fails_waiters_and_later_turns() {
    let g = Gate::new();
    let u = Units::new(0);
    let blocked = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || {
            g.turn(deadline(10_000), Order::Queued)
                .unwrap()
                .admit(|| u.take())
        })
    };
    until(|| g.lock().blocked == 1);
    let queued = {
        let g = g.clone();
        std::thread::spawn(move || g.turn(deadline(10_000), Order::Queued).map(drop))
    };
    until(|| g.waiters() == 2);
    g.close();
    for r in [blocked.join().unwrap(), queued.join().unwrap()] {
        assert_eq!(code(&r), Some(propel_proto::ErrorCode::DaemonUnreachable));
    }
    assert_eq!(
        g.turn(None, Order::Queued).unwrap_err().code(),
        propel_proto::ErrorCode::DaemonUnreachable
    );
    assert_eq!(g.waiters(), 0);
}

#[test]
fn a_stopped_waiter_leaves_the_queue_either_way() {
    let gate = Gate::new();
    let units = Units::new(0);
    // Waiting for its turn (another holds it), then stopped.
    let held = gate.turn(None, Order::Queued).unwrap();
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (g, f) = (gate.clone(), flag.clone());
    let t = std::thread::spawn(move || {
        crate::boot::with_cancel(f, || g.turn(deadline(5_000), Order::Queued).map(drop))
    });
    until(|| gate.waiters() == 2);
    flag.store(true, Ordering::SeqCst);
    let e = t.join().unwrap().unwrap_err();
    assert!(e.to_string().contains("while queued for capacity"), "{e}");
    assert_eq!(gate.waiters(), 1);
    drop(held);
    // Blocked on capacity, then stopped.
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (g, f, u) = (gate.clone(), flag.clone(), units.clone());
    let t = std::thread::spawn(move || {
        crate::boot::with_cancel(f, || {
            g.turn(deadline(5_000), Order::Queued)
                .and_then(|t| t.admit(|| u.take()))
        })
    });
    until(|| gate.lock().blocked == 1);
    flag.store(true, Ordering::SeqCst);
    let e = t.join().unwrap().unwrap_err();
    assert!(e.to_string().contains("while queued for capacity"), "{e}");
    assert_eq!(gate.waiters(), 0);
    assert_eq!(gate.lock().blocked, 0);
    gate.turn(None, Order::Queued).unwrap().admit(|| Ok(())).unwrap();
}

/// A request that fails while queued (its deadline passed, or it had none) is told what the
/// blocked request ahead of it is short of, in that one's unit; with nobody blocked, that it never
/// got a turn. The shortfall goes with the last blocked turn.
#[test]
fn a_refusal_while_queued_names_the_shortfall_of_the_request_ahead() {
    let g = Gate::new();
    let u = Units::new(0);
    // Behind a turn that is only busy: no shortfall to name.
    let held = g.turn(None, Order::Queued).unwrap();
    let e = g.turn(deadline(20), Order::Queued).unwrap_err();
    let PropelError::CapacityExhausted {
        unit,
        need,
        available,
        ..
    } = &e
    else {
        panic!("{e}")
    };
    assert_eq!((unit.as_str(), *need, *available), ("instances", 1, 0), "{e}");
    drop(held);

    let head = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || g.turn(deadline(5000), Order::Queued).unwrap().admit(|| u.take()))
    };
    until(|| g.lock().blocked == 1);
    for e in [
        g.turn(deadline(30), Order::Queued).unwrap_err(),
        g.turn(None, Order::Queued).unwrap_err(),
    ] {
        let PropelError::CapacityExhausted {
            unit,
            need,
            available,
            resource,
            ..
        } = &e
        else {
            panic!("{e}")
        };
        assert_eq!((unit.as_str(), *need, *available), ("pages", 1024, 300), "{e}");
        assert!(resource.starts_with("2 MiB hugepages ("), "{e}");
        assert!(resource.contains("the request ahead of it waits for this"), "{e}");
        assert!(
            e.to_string().contains("still queued") || e.to_string().contains("already queued"),
            "{e}"
        );
    }
    // A priority turn blocked in front of it, short of something else: those queued behind
    // both are told of the first one in the queue's order.
    let other = PropelError::CapacityExhausted {
        unit: "MiB".into(),
        resource: "checkpoint staging RAM".into(),
        need: 4096,
        available: 1000,
        retry_after_s: 2,
    };
    let ahead = {
        let (g, other) = (g.clone(), other.clone());
        std::thread::spawn(move || {
            g.turn(deadline(150), Order::First)
                .unwrap()
                .admit(|| Err::<(), _>(other.clone()))
        })
    };
    until(|| g.lock().blocked == 2);
    let e = g.turn(None, Order::Queued).unwrap_err();
    assert!(
        e.to_string()
            .starts_with("capacity exhausted: checkpoint staging RAM ("),
        "{e}"
    );
    // It gives up: the spawn's shortfall is the first one again.
    assert_eq!(ahead.join().unwrap().unwrap_err(), other);
    let e = g.turn(None, Order::Queued).unwrap_err();
    assert!(
        e.to_string().starts_with("capacity exhausted: 2 MiB hugepages ("),
        "{e}"
    );
    u.give(&g);
    head.join().unwrap().unwrap();
    assert!(g.lock().short.is_empty(), "gone with the blocked turns");
}

#[test]
fn a_deadline_is_none_for_no_wait_and_never_overflows() {
    assert!(deadline(0).is_none());
    let t = Instant::now();
    let d = deadline(1_000).unwrap();
    assert!(d >= t + Duration::from_millis(1_000) && d <= Instant::now() + Duration::from_millis(1_000));
    // Longer than the clock counts: no panic, just a wait that never ends.
    assert!(deadline(u64::MAX).unwrap() > Instant::now() + Duration::from_secs(100 * 365 * 86_400));
}

#[test]
fn a_wait_says_what_it_waits_for() {
    assert_eq!(
        Wait::Short(&short()).line(),
        "waiting for room: needs 2048 MiB, 600 MiB available"
    );
    assert_eq!(
        Wait::Behind(&short()).line(),
        "waiting for room: queued behind a request that needs 2048 MiB, 600 MiB available"
    );
    assert_eq!(
        Wait::Short(&PropelError::Internal("x".into())).line(),
        "waiting for room"
    );
}

/// A build's admission of `units` through gate `g` until `deadline`: what it was told while it
/// waited, and its holds (each gives its unit back when dropped, as a VM's room does).
fn build_admits(
    g: &Arc<Gate>,
    u: &Arc<Units>,
    deadline: Option<Instant>,
) -> (Result<Vec<Hold>>, Vec<String>) {
    use crate::build::Admission;
    /// A unit held until dropped (without a release of its own: the admission's hold sends it).
    struct Unit(Arc<Units>);
    impl Drop for Unit {
        fn drop(&mut self) {
            self.0.n.fetch_add(1, Ordering::SeqCst);
        }
    }
    let a = BuildAdmission {
        gate: g.clone(),
        deadline,
    };
    let mut told = Vec::new();
    let r = a.admit(
        &mut || u.take().map(|()| vec![Hold::new(0, Unit(u.clone()))]),
        &mut |l| told.push(l),
    );
    (r, told)
}

/// A build short of room waits in the gate, says so once, and goes on once room is released; its
/// holds wake a blocked head when they go. Without a deadline it is refused at once, silently;
/// past it, with its own shortfall.
#[test]
fn a_build_waits_for_room_and_its_room_wakes_the_head_when_it_goes() {
    let g = Gate::new();
    let u = Units::new(0);
    let build = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || build_admits(&g, &u, deadline(5_000)))
    };
    until(|| g.lock().blocked == 1);
    // A release that frees nothing: it tries again and still waits, telling nobody again.
    let tries = u.tries();
    g.released();
    until(|| u.tries() > tries && g.lock().blocked == 1);
    u.give(&g);
    let (holds, told) = build.join().unwrap();
    let holds = holds.unwrap();
    assert_eq!(told, ["waiting for room: needs 2048 MiB, 600 MiB available"]);
    assert_eq!(g.waiters(), 0);

    // A spawn blocked behind the build's room is let in when the build's VM goes.
    let head = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || g.turn(deadline(5_000), Order::Queued).unwrap().admit(|| u.take()))
    };
    until(|| g.lock().blocked == 1);
    drop(holds);
    head.join().unwrap().unwrap();

    // No deadline: today's instant refusal, nothing said.
    let t = Instant::now();
    let (r, told) = build_admits(&g, &u, None);
    assert_eq!(r.unwrap_err(), short());
    assert!(told.is_empty() && t.elapsed() < Duration::from_millis(100));
    // Its deadline passed before this admission (a long bake): a turn that is only busy is
    // still waited for, and the build tries once.
    u.give(&g);
    let held = g.turn(None, Order::Queued).unwrap();
    let late = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || build_admits(&g, &u, Some(Instant::now())))
    };
    until(|| g.waiters() == 2);
    std::thread::sleep(Duration::from_millis(30));
    drop(held);
    let (holds, told) = late.join().unwrap();
    assert!(told.is_empty());
    drop(holds.unwrap());
    u.take().unwrap();
    // Past its deadline: its own shortfall, out of the queue.
    let t = Instant::now();
    let (r, told) = build_admits(&g, &u, deadline(60));
    assert_eq!(r.unwrap_err(), short());
    assert!(t.elapsed() >= Duration::from_millis(60));
    assert_eq!(told.len(), 1);
    assert_eq!((g.waiters(), g.lock().blocked), (0, 0));
}

/// RAM comes back from what the gate doesn't see, too: a blocked head asks again by itself.
#[test]
fn a_blocked_head_asks_again_without_a_release() {
    let g = Gate::new();
    let u = Units::new(0);
    let head = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || {
            g.turn(deadline(30_000), Order::Queued)
                .unwrap()
                .admit(|| u.take())
        })
    };
    until(|| g.lock().blocked == 1);
    u.n.fetch_add(1, Ordering::SeqCst);
    head.join().unwrap().unwrap();
}

/// A build asking for its hot tier of one unit of `u` until `deadline`, on a thread: how that went,
/// and what it was told while it waited.
fn makes_hot(
    g: &Arc<Gate>,
    u: &Arc<Units>,
    deadline: Option<Instant>,
) -> std::thread::JoinHandle<(Result<()>, Vec<String>)> {
    use crate::build::Admission;
    let (gate, u) = (g.clone(), u.clone());
    std::thread::spawn(move || {
        let d = tempfile::tempdir().unwrap();
        let mut told = Vec::new();
        let r = BuildAdmission { gate, deadline }.hot(
            &mut || {
                u.take()?;
                HotFile::create(&crate::manifest::HotKind::Tmpfs, &d.path().join("hot"), 0)
            },
            &mut |l| told.push(l),
        );
        (r.map(drop), told)
    })
}

/// A build's hot tier waits for nobody in the queue: the build holds room a blocked head may wait
/// for. Its wait outlasts a deadline that has passed, since its boot is done; others hold back
/// meanwhile.
#[test]
fn a_builds_hot_tier_goes_ahead_of_the_queue() {
    let g = Gate::new();
    let (head_units, hot_units) = (Units::new(0), Units::new(0));
    let head = {
        let (g, u) = (g.clone(), head_units.clone());
        std::thread::spawn(move || {
            g.turn(deadline(30_000), Order::Queued)
                .unwrap()
                .admit(|| u.take())
        })
    };
    until(|| g.lock().blocked == 1);
    let hot = makes_hot(&g, &hot_units, Some(Instant::now()));
    until(|| g.lock().blocked == 2);
    assert_eq!(g.waiters(), 2);
    // Room for the head is the build's first.
    let tries = head_units.tries();
    head_units.give(&g);
    until(|| hot_units.tries() >= 2);
    assert_eq!(head_units.tries(), tries);
    // A reset brings its own room.
    g.turn(deadline(5_000), Order::WithRoom)
        .unwrap()
        .admit(|| Ok(()))
        .unwrap();
    hot_units.give(&g);
    let (r, told) = hot.join().unwrap();
    r.unwrap();
    assert_eq!(told, ["waiting for room: needs 2048 MiB, 600 MiB available"]);
    head.join().unwrap().unwrap();
    assert_eq!((g.waiters(), g.lock().blocked), (0, 0));
}

/// An admission that takes long (it waits for a disk tier) delays no finished build.
#[test]
fn a_builds_hot_tier_needs_no_turn() {
    let g = Gate::new();
    let held = g.turn(None, Order::Queued).unwrap();
    let (r, told) = makes_hot(&g, &Units::new(1), None).join().unwrap();
    r.unwrap();
    assert!(told.is_empty());
    drop(held);
}

/// Two finished builds wait at once: room that only the first one's smaller file fits goes to it,
/// whatever the second waits for, and so does the room a blocked reset stands before.
#[test]
fn finished_builds_never_wait_for_each_other() {
    let g = Gate::new();
    let (a_units, b_units, other) = (Units::new(0), Units::new(0), Units::new(0));
    let a = makes_hot(&g, &a_units, deadline(30_000));
    until(|| g.lock().blocked == 1);
    let b = makes_hot(&g, &b_units, deadline(30_000));
    until(|| g.lock().blocked == 2);
    let retry = {
        let (g, u) = (g.clone(), other.clone());
        std::thread::spawn(move || {
            g.turn(deadline(30_000), Order::WithRoom)
                .unwrap()
                .admit(|| u.take())
        })
    };
    until(|| g.lock().blocked == 3);
    a_units.give(&g);
    a.join().unwrap().0.unwrap();
    // (They look again as room is given, and count as blocked once more when it isn't for them.)
    until(|| g.lock().blocked == 2);
    b_units.give(&g);
    b.join().unwrap().0.unwrap();
    other.give(&g);
    retry.join().unwrap().unwrap();
}

/// One that may not wait still asks for a moment: RAM of a VM that just ended is on its way.
#[test]
fn a_finished_build_that_may_not_wait_settles() {
    let g = Gate::new();
    let u = Units::new(0);
    let t = Instant::now();
    let hot = makes_hot(&g, &u, None);
    until(|| g.lock().blocked == 1);
    u.n.fetch_add(1, Ordering::SeqCst);
    hot.join().unwrap().0.unwrap();
    let (r, _) = makes_hot(&g, &u, None).join().unwrap();
    assert_eq!(r.unwrap_err(), short());
    assert!(t.elapsed() < HOT_SETTLE * 3);
    assert_eq!((g.waiters(), g.lock().blocked), (0, 0));
    // A shutdown ends it.
    let hot = makes_hot(&g, &u, deadline(30_000));
    until(|| g.lock().blocked == 1);
    g.close();
    assert!(hot.join().unwrap().0.is_err());
}

/// Builds and spawns share one queue: a build queued behind a blocked spawn says what that one
/// waits for and is admitted before a spawn that came after it.
#[test]
fn builds_and_spawns_are_admitted_in_arrival_order() {
    let g = Gate::new();
    let u = Units::new(0);
    let order = Arc::new(Mutex::new(Vec::new()));
    let spawn = |name: &'static str| {
        let (g, u, order) = (g.clone(), u.clone(), order.clone());
        std::thread::spawn(move || {
            let r = g.turn(deadline(5_000), Order::Queued).unwrap().admit(|| u.take());
            order.lock().unwrap().push(name);
            r
        })
    };
    let head = spawn("head");
    until(|| g.lock().blocked == 1);
    let build = {
        let (g, u, order) = (g.clone(), u.clone(), order.clone());
        std::thread::spawn(move || {
            let r = build_admits(&g, &u, deadline(5_000));
            order.lock().unwrap().push("build");
            r
        })
    };
    until(|| g.waiters() == 2);
    let later = spawn("later");
    until(|| g.waiters() == 3);
    for admitted in 1..=3 {
        u.give(&g);
        // Whoever took it says so a moment later.
        until(|| order.lock().unwrap().len() == admitted);
    }
    head.join().unwrap().unwrap();
    let (holds, told) = build.join().unwrap();
    later.join().unwrap().unwrap();
    assert_eq!(*order.lock().unwrap(), ["head", "build", "later"]);
    assert_eq!(
        told,
        ["waiting for room: queued behind a request that needs 2048 MiB, 600 MiB available"]
    );
    assert_eq!(holds.unwrap().len(), 1);
}

/// A build whose client went away leaves the queue, whether it waited for its turn or for room.
#[test]
fn a_cancelled_build_leaves_the_queue() {
    let g = Gate::new();
    let u = Units::new(0);
    for blocked_ahead in [true, false] {
        let head = blocked_ahead.then(|| {
            let (g, u) = (g.clone(), u.clone());
            std::thread::spawn(move || g.turn(deadline(5_000), Order::Queued).unwrap().admit(|| u.take()))
        });
        if blocked_ahead {
            until(|| g.lock().blocked == 1);
        }
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let build = {
            let (g, u, f) = (g.clone(), u.clone(), flag.clone());
            std::thread::spawn(move || crate::boot::with_cancel(f, || build_admits(&g, &u, deadline(5_000))))
        };
        until(|| g.lock().blocked == 1 && g.waiters() == 1 + u32::from(blocked_ahead));
        flag.store(true, Ordering::SeqCst);
        let (r, told) = build.join().unwrap();
        let e = r.unwrap_err();
        assert!(e.to_string().contains("while queued for capacity"), "{e}");
        assert_eq!(told.len(), 1);
        assert_eq!(g.waiters(), u32::from(blocked_ahead));
        if let Some(h) = head {
            u.give(&g);
            h.join().unwrap().unwrap();
        }
    }
    assert_eq!((g.waiters(), g.lock().blocked), (0, 0));
}

/// A build without a deadline is refused at once while another request waits for room, told
/// what that one is short of, as a spawn would be.
#[test]
fn a_build_without_a_deadline_fails_fast_behind_a_blocked_request() {
    let g = Gate::new();
    let u = Units::new(0);
    let head = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || g.turn(deadline(5_000), Order::Queued).unwrap().admit(|| u.take()))
    };
    until(|| g.lock().blocked == 1);
    let tries = u.tries();
    let (r, told) = build_admits(&g, &u, None);
    let e = r.unwrap_err();
    let PropelError::CapacityExhausted {
        unit,
        need,
        available,
        ..
    } = &e
    else {
        panic!("{e}")
    };
    assert_eq!((unit.as_str(), *need, *available), ("pages", 1024, 300), "{e}");
    assert!(e.to_string().contains("already queued"), "{e}");
    assert!(told.is_empty());
    assert_eq!(u.tries(), tries, "never tried");
    u.give(&g);
    head.join().unwrap().unwrap();
}

/// A first turn that gives up in front of a blocked head waited only for a busy turn: it
/// names no shortfall but its own wait for a turn.
#[test]
fn a_first_turn_timing_out_names_no_shortfall_behind_it() {
    let g = Gate::new();
    let u = Units::new(0);
    let head = {
        let (g, u) = (g.clone(), u.clone());
        std::thread::spawn(move || g.turn(deadline(5_000), Order::Queued).unwrap().admit(|| u.take()))
    };
    until(|| g.lock().blocked == 1);
    let busy = g.turn(None, Order::First).unwrap();
    let e = g.turn(deadline(30), Order::First).unwrap_err();
    let PropelError::CapacityExhausted {
        unit,
        need,
        available,
        ..
    } = &e
    else {
        panic!("{e}")
    };
    assert_eq!((unit.as_str(), *need, *available), ("instances", 1, 0), "{e}");
    drop(busy);
    u.give(&g);
    head.join().unwrap().unwrap();
}

/// One that may not wait queues behind a turn that is only busy, and is refused as soon as that
/// turn, or a finished build, starts to wait for capacity.
#[test]
fn a_turn_without_a_deadline_gives_up_once_one_ahead_waits_for_capacity() {
    let g = Gate::new();
    let queued = |order| {
        let g = g.clone();
        std::thread::spawn(move || g.turn(None, order).map(drop))
    };
    // Behind a finished build that starts to wait: a checkpoint's kind of turn too.
    let hot_units = Units::new(0);
    for order in [Order::Queued, Order::First] {
        let busy = g.turn(None, Order::Queued).unwrap();
        let later = queued(order);
        until(|| g.waiters() == 2);
        let hot = makes_hot(&g, &hot_units, deadline(30_000));
        assert_eq!(code(&later.join().unwrap()), code(&Err(short())));
        hot_units.give(&g);
        hot.join().unwrap().0.unwrap();
        drop(busy);
    }
    // Behind a turn whose admission is refused.
    let u = Units::new(0);
    let busy = g.turn(deadline(30_000), Order::Queued).unwrap();
    let later = queued(Order::Queued);
    until(|| g.waiters() == 2);
    let head = {
        let u = u.clone();
        std::thread::spawn(move || busy.admit(|| u.take()))
    };
    let e = later.join().unwrap().unwrap_err();
    assert!(
        e.to_string().contains("the request ahead of it waits for this"),
        "{e}"
    );
    u.give(&g);
    head.join().unwrap().unwrap();
    assert_eq!((g.waiters(), g.lock().blocked), (0, 0));
}

/// Only a turn that brings its room admits before a finished build's hot tier, whoever queued
/// first: a checkpoint's new room could be what the build waits for.
#[test]
fn a_finished_build_goes_before_all_but_those_who_bring_their_room() {
    let g = Gate::new();
    let u = Units::new(0);
    let hot = makes_hot(&g, &u, deadline(30_000));
    until(|| g.lock().blocked == 1);
    let tried = Units::new(1);
    let snap = {
        let (g, u) = (g.clone(), tried.clone());
        std::thread::spawn(move || g.turn(deadline(30_000), Order::First).unwrap().admit(|| u.take()))
    };
    until(|| g.waiters() == 2);
    g.turn(deadline(5_000), Order::WithRoom)
        .unwrap()
        .admit(|| Ok(()))
        .unwrap();
    assert_eq!(tried.tries(), 0);
    u.give(&g);
    hot.join().unwrap().0.unwrap();
    snap.join().unwrap().unwrap();
    // Queued the other way round, the one with its room is still ahead.
    let busy = g.turn(None, Order::Queued).unwrap();
    let mut s = g.lock();
    let (with_room, first, queued) = (
        s.enqueue(Order::WithRoom),
        s.enqueue(Order::First),
        s.enqueue(Order::Queued),
    );
    let order: Vec<u64> = s.queue.iter().map(|&(t, _)| t).collect();
    assert_eq!(order, [with_room, first, busy.ticket, queued]);
}
