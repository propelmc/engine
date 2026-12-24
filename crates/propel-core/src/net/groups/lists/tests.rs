use super::super::tests::{self as registry, hub, resolve};
use super::*;
use crate::net::groups::service_ip;
use crate::net::slots::{GuestLink, SlotNet};
use propel_proto::api::CreateNetworkRequest;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(10);

/// A VM's program: what it was told, in order.
#[derive(Debug, Default)]
struct Fake {
    told: Mutex<Vec<Vec<Backend>>>,
    /// It never answers again.
    hangs: AtomicBool,
    /// Why it was ended, each time.
    ends: Mutex<Vec<String>>,
    /// It says that it was asked, and answers when it may.
    slow: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}

impl Program for Fake {
    fn reach(&self, backends: &[Backend]) -> Result<()> {
        if let Some((asked, go)) = &*self.slow.lock().unwrap() {
            asked.send(()).unwrap();
            go.recv_timeout(LIMIT).unwrap();
        }
        self.told.lock().unwrap().push(backends.to_vec());
        if self.hangs.load(Ordering::SeqCst) {
            return Err(PropelError::Internal("no answer".into()));
        }
        Ok(())
    }

    fn end(&self, why: String) {
        self.ends.lock().unwrap().push(why);
    }
}

impl Fake {
    /// One that answers only when it may: hears that it was asked, and lets it.
    fn slow() -> (Arc<Fake>, Receiver<()>, Sender<()>) {
        let ((asked, was_asked), (go, wait)) = (channel(), channel());
        let f = Fake {
            slow: Mutex::new(Some((asked, wait))),
            ..Fake::default()
        };
        (Arc::new(f), was_asked, go)
    }

    fn take(&self) -> Vec<Vec<Backend>> {
        std::mem::take(&mut *self.told.lock().unwrap())
    }

    fn ends(&self) -> usize {
        self.ends.lock().unwrap().len()
    }
}

/// Groups as they are on macOS.
fn groups() -> Groups {
    let net = SlotNet {
        link: GuestLink::Inside,
        ..SlotNet::default()
    };
    Groups::new(net, Arc::new(registry::Fake::default()))
}

/// Starts the program of instance `id` in slot `n`, which is ready then.
fn start(g: &Groups, id: &str, n: u16) -> Arc<Fake> {
    let f = Arc::new(Fake::default());
    run(g, id, n, &f);
    f
}

fn run(g: &Groups, id: &str, n: u16, f: &Arc<Fake>) {
    g.started(id, n, f.clone()).unwrap();
    g.attach(id, n);
}

fn list(v: &[(u8, &str)]) -> Vec<Backend> {
    let one = |(k, id): &(u8, &str)| Backend {
        service: service_ip(*k),
        instance: format!("ins_{id}"),
    };
    v.iter().map(one).collect()
}

/// Waits until `f` is so.
fn until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + LIMIT;
    while !f() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A network of proxies `p` and `q` in front of backend `a`.
fn two_proxies() -> CreateNetworkRequest {
    let mut both = hub("hub", "p", &[("a", "lobby")]);
    both.members.extend(hub("hub", "q", &[]).members);
    both
}

#[test]
fn a_proxy_is_told_whom_it_reaches_and_nobody_else_is_told_anything() {
    let g = groups();
    let [p, a, b, c] =
        [("p", 1), ("a", 2), ("b", 3), ("c", 4)].map(|(i, n)| start(&g, &format!("ins_{i}"), n));
    let view = g
        .create(&hub("hub", "p", &[("a", "lobby"), ("b", "games")]), &resolve)
        .unwrap();
    assert_eq!(view.members[2].address.as_deref(), Some("172.16.1.2:25565"));
    assert_eq!(p.take(), [list(&[(1, "a"), (2, "b")])]);
    // One is reset: its successor has the same address, once it is ready.
    g.rename("ins_a", "ins_a2");
    assert!(g.detach_slot(2));
    let a2 = Arc::new(Fake::default());
    g.started("ins_a2", 2, a2.clone()).unwrap();
    assert!(p.take().is_empty(), "it isn't ready");
    g.attach("ins_a2", 2);
    assert_eq!(p.take(), [list(&[(1, "a2"), (2, "b")])]);
    // One is killed.
    assert!(g.detach_slot(3));
    assert_eq!(p.take(), [list(&[(1, "a2")])]);
    g.forget("ins_b");
    assert!(p.take().is_empty(), "it knew that");
    // Somebody else starts and ends.
    start(&g, "ins_d", 3);
    assert!(g.detach_slot(3) && g.detach_slot(9));
    g.delete("hub").unwrap();
    assert_eq!(p.take(), [list(&[])]);
    for f in [a, a2, b, c] {
        assert!(f.take().is_empty());
    }
    assert_eq!(p.ends(), 0);
    // A daemon's end.
    g.create(&hub("hub", "p", &[("a2", "lobby")]), &resolve).unwrap();
    assert_eq!(p.take().len(), 1);
    g.clear();
    assert!(g.is_empty() && p.take().is_empty());
}

/// Whoever replaces an instance has the turn that every spawn waits for.
#[test]
fn a_reset_waits_for_no_proxy() {
    let g = groups();
    let p = start(&g, "ins_p", 1);
    start(&g, "ins_q", 2);
    start(&g, "ins_a", 3);
    g.create(&two_proxies(), &resolve).unwrap();
    p.take();
    // It doesn't answer now, which nobody notices: neither when a backend is replaced nor when a proxy is.
    let ((asked, was_asked), (go, wait)) = (channel(), channel());
    *p.slow.lock().unwrap() = Some((asked, wait));
    for (old, new, n) in [("ins_a", "ins_a2", 3), ("ins_q", "ins_q2", 2)] {
        g.rename(old, new);
        assert!(g.detach_slot(n));
        assert!(was_asked.try_recv().is_err(), "{old}");
    }
    // Its list still has the one that is gone. A successor that never starts leaves the network, which is a
    // change like any other.
    go.send(()).unwrap();
    g.forget("ins_a2");
    assert_eq!(p.take(), [list(&[])]);
}

#[test]
fn a_network_is_gone_from_every_list_when_it_is_deleted() {
    let g = groups();
    let p = start(&g, "ins_p", 1);
    start(&g, "ins_a", 2);
    let one = hub("hub", "p", &[("a", "lobby")]);
    g.create(&one, &resolve).unwrap();
    // While its backend is being replaced.
    g.rename("ins_a", "ins_a2");
    g.delete("hub").unwrap();
    assert_eq!(p.take(), [list(&[(1, "a")]), list(&[])]);
    // While its proxy starts, before the program runs: nobody ever tells that one.
    g.create(&one, &resolve).unwrap();
    assert!(g.detach_slot(1));
    p.take();
    g.delete("hub").unwrap();
    g.started("ins_p", 1, p.clone()).unwrap();
    assert!(p.take().is_empty());
    assert!(g.detach_slot(1));
    // While its program is told its first list: it isn't gone before that is over.
    g.create(&one, &resolve).unwrap();
    let (p, was_asked, go) = Fake::slow();
    std::thread::scope(|s| {
        let started = s.spawn(|| g.started("ins_p", 1, p.clone()));
        was_asked.recv_timeout(LIMIT).unwrap();
        let deleted = s.spawn(|| g.delete("hub"));
        until("it is no network any more", || g.is_empty());
        std::thread::sleep(Duration::from_millis(20));
        assert!(!deleted.is_finished() && !started.is_finished());
        go.send(()).unwrap();
        was_asked.recv_timeout(LIMIT).unwrap();
        assert!(!deleted.is_finished());
        go.send(()).unwrap();
        started.join().unwrap().unwrap();
        deleted.join().unwrap().unwrap();
    });
    assert_eq!(p.take(), [list(&[(1, "a")]), list(&[])]);
}

#[test]
fn a_proxys_program_has_its_list_once_it_started() {
    let g = groups();
    start(&g, "ins_p", 1);
    start(&g, "ins_a", 2);
    g.create(&hub("hub", "p", &[("a", "lobby"), ("b", "games")]), &resolve)
        .unwrap();
    // The proxy is reset, or sleeps and wakes. While its next program starts, one backend goes and
    // another comes.
    g.rename("ins_p", "ins_p2");
    assert!(g.detach_slot(1) && g.detach_slot(2));
    start(&g, "ins_b", 3);
    let p = Arc::new(Fake::default());
    g.started("ins_p2", 1, p.clone()).unwrap();
    assert_eq!(p.take(), [list(&[(2, "b")])]);
    // Its guest is ready: nothing new.
    g.attach("ins_p2", 1);
    assert!(p.take().is_empty());
    // One that doesn't take it doesn't start.
    assert!(g.detach_slot(1));
    p.hangs.store(true, Ordering::SeqCst);
    let e = g.started("ins_p2", 1, p.clone()).unwrap_err();
    assert!(e.to_string().contains("no answer"), "{e}");
    assert_eq!(p.ends(), 1);
    p.take();
    // On Linux nobody has a list.
    let (linux, _) = registry::groups();
    linux
        .create(&hub("hub", "p", &[("a", "lobby")]), &resolve)
        .unwrap();
    linux.attach("ins_a", 2);
    linux.started("ins_p", 1, p.clone()).unwrap();
    assert!(p.take().is_empty());
}

#[test]
fn a_program_that_does_not_answer_is_ended() {
    let g = groups();
    let p = start(&g, "ins_p", 1);
    let q = start(&g, "ins_q", 2);
    start(&g, "ins_a", 3);
    p.hangs.store(true, Ordering::SeqCst);
    let e = g.create(&two_proxies(), &resolve).unwrap_err();
    assert!(e.to_string().contains("no answer"), "{e}");
    // All or nothing: the other one was told, and then told again.
    assert!(g.is_empty());
    assert_eq!(q.take(), [list(&[(1, "a")]), list(&[])]);
    assert_eq!(q.ends(), 0);
    let why = p.ends.lock().unwrap()[0].clone();
    assert!(
        why.starts_with("stopped, as it didn't") && why.ends_with("network: no answer"),
        "{why}"
    );
    // Its slot goes back: nobody asks it anything.
    p.take();
    assert!(g.detach_slot(1));
    g.create(&hub("hub", "q", &[("a", "lobby")]), &resolve).unwrap();
    assert!(p.take().is_empty());
    // A change that nobody waits for ends it as well.
    q.hangs.store(true, Ordering::SeqCst);
    assert!(g.detach_slot(3));
    assert_eq!(q.ends(), 1);
}

#[test]
fn a_slow_program_keeps_only_those_waiting_whose_change_it_is() {
    let g = groups();
    let (p, was_asked, go) = Fake::slow();
    run(&g, "ins_p", 1, &p);
    let q = start(&g, "ins_q", 2);
    start(&g, "ins_a", 3);
    let mut both = two_proxies();
    both.members
        .extend(hub("hub", "p", &[("b", "games")]).members.pop());
    std::thread::scope(|s| {
        let made = s.spawn(|| g.create(&both, &resolve));
        was_asked.recv_timeout(LIMIT).unwrap();
        // The group's other proxy is told all the same.
        until("the other one knows", || !q.told.lock().unwrap().is_empty());
        // Everybody else goes on: other servers start and end, other networks are made.
        start(&g, "ins_x", 4);
        start(&g, "ins_y", 5);
        g.create(&hub("other", "x", &[("y", "lobby")]), &resolve).unwrap();
        assert_eq!(g.list().len(), 2);
        assert!(g.detach_slot(5));
        // One more change to its own group, before it answered the first: that waits, and it is told of the
        // groups as they are by then.
        let more = s.spawn(|| {
            start(&g, "ins_b", 6);
        });
        until("it is ready", || g.lock().reg.attached.contains_key("ins_b"));
        assert!(!made.is_finished() && !more.is_finished());
        go.send(()).unwrap();
        was_asked.recv_timeout(LIMIT).unwrap();
        go.send(()).unwrap();
        more.join().unwrap();
        made.join().unwrap().unwrap();
    });
    let all = [list(&[(1, "a")]), list(&[(1, "a"), (2, "b")])];
    assert_eq!(p.take(), all);
    assert_eq!(q.take(), all);
}
