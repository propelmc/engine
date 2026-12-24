use super::super::tests::{self as registry, hub, resolve};
use super::*;
use crate::PropelError;
use crate::net::groups::service_ip;
use crate::net::slots::{GuestLink, SlotNet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(10);

/// A VM's program: what it was told, in order.
#[derive(Debug, Default)]
struct Fake {
    told: Mutex<Vec<Vec<Backend>>>,
    /// It never answers again.
    hangs: AtomicBool,
    ends: AtomicUsize,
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

    fn end(&self) {
        self.ends.fetch_add(1, Ordering::SeqCst);
    }
}

impl Fake {
    fn take(&self) -> Vec<Vec<Backend>> {
        std::mem::take(&mut *self.told.lock().unwrap())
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

/// Starts the program of instance `id` in slot `n`; and says that it is ready, unless it is `early`.
fn start(g: &Groups, id: &str, n: u16, early: bool) -> Arc<Fake> {
    let f = Arc::new(Fake::default());
    g.started(id, n, f.clone(), g.starting(id));
    if !early {
        g.attach(id, n);
    }
    f
}

fn list(v: &[(u8, &str)]) -> Vec<Backend> {
    let one = |(k, id): &(u8, &str)| Backend {
        service: service_ip(*k),
        instance: format!("ins_{id}"),
    };
    v.iter().map(one).collect()
}

#[test]
fn a_proxy_is_told_whom_it_reaches_and_nobody_else_is_told_anything() {
    let g = groups();
    let [p, a, b, c] =
        [("p", 1), ("a", 2), ("b", 3), ("c", 4)].map(|(i, n)| start(&g, &format!("ins_{i}"), n, false));
    let view = g
        .create(&hub("hub", "p", &[("a", "lobby"), ("b", "games")]), &resolve)
        .unwrap();
    assert_eq!(view.members[2].address.as_deref(), Some("172.16.1.2:25565"));
    assert_eq!(p.take(), [list(&[(1, "a"), (2, "b")])]);
    // One is reset: its links are gone before its successor runs, which has the same address.
    g.rename("ins_a", "ins_a2");
    assert_eq!(p.take(), [list(&[(2, "b")])]);
    assert!(g.detach_slot(2));
    assert!(g.starting("ins_a2").is_empty(), "a backend reaches nobody");
    let a2 = start(&g, "ins_a2", 2, true);
    assert!(p.take().is_empty(), "it isn't ready");
    g.attach("ins_a2", 2);
    assert_eq!(p.take(), [list(&[(1, "a2"), (2, "b")])]);
    // One is killed.
    assert!(g.detach_slot(3));
    assert_eq!(p.take(), [list(&[(1, "a2")])]);
    g.forget("ins_b");
    assert!(p.take().is_empty(), "it knew that");
    // Somebody else starts and ends.
    start(&g, "ins_d", 3, false);
    assert!(g.detach_slot(3) && g.detach_slot(9));
    g.delete("hub").unwrap();
    assert_eq!(p.take(), [list(&[])]);
    for f in [a, a2, b, c] {
        assert!(f.take().is_empty());
    }
    assert_eq!(p.ends.load(Ordering::SeqCst), 0);
    // A daemon's end.
    g.create(&hub("hub", "p", &[("a2", "lobby")]), &resolve).unwrap();
    assert_eq!(p.take().len(), 1);
    g.clear();
    assert!(g.is_empty() && p.take().is_empty());
}

#[test]
fn a_proxys_program_starts_with_its_list() {
    let g = groups();
    start(&g, "ins_p", 1, false);
    start(&g, "ins_a", 2, false);
    g.create(&hub("hub", "p", &[("a", "lobby"), ("b", "games")]), &resolve)
        .unwrap();
    // The proxy is reset, or sleeps and wakes: its next program has the list before its guest runs.
    g.rename("ins_p", "ins_p2");
    assert!(g.detach_slot(1));
    let first = g.starting("ins_p2");
    assert_eq!(first, list(&[(1, "a")]));
    // While it starts, one backend goes and another comes: it hears of both at once.
    assert!(g.detach_slot(2));
    start(&g, "ins_b", 3, false);
    let p = Arc::new(Fake::default());
    g.started("ins_p2", 1, p.clone(), first);
    assert_eq!(p.take(), [list(&[(2, "b")])]);
    // Its guest is ready: nothing new.
    g.attach("ins_p2", 1);
    assert!(p.take().is_empty());
    // On Linux nobody has a list.
    let (linux, _) = registry::groups();
    linux
        .create(&hub("hub", "p", &[("a", "lobby")]), &resolve)
        .unwrap();
    linux.attach("ins_a", 2);
    assert!(linux.starting("ins_p").is_empty());
    linux.started("ins_p", 1, p.clone(), vec![]);
    assert!(p.take().is_empty());
}

#[test]
fn a_program_that_does_not_answer_is_ended() {
    let g = groups();
    let p = start(&g, "ins_p", 1, false);
    let q = start(&g, "ins_q", 2, false);
    start(&g, "ins_a", 3, false);
    p.hangs.store(true, Ordering::SeqCst);
    let mut both = hub("hub", "p", &[("a", "lobby")]);
    both.members.extend(hub("hub", "q", &[]).members);
    let e = g.create(&both, &resolve).unwrap_err();
    assert!(e.to_string().contains("no answer"), "{e}");
    // All or nothing: the other one was told, and then told again.
    assert!(g.is_empty());
    assert_eq!(q.take(), [list(&[(1, "a")]), list(&[])]);
    assert_eq!(q.ends.load(Ordering::SeqCst), 0);
    assert!(p.ends.load(Ordering::SeqCst) > 0);
    // Its slot goes back: nobody asks it anything.
    p.take();
    assert!(g.detach_slot(1));
    g.create(&hub("hub", "q", &[("a", "lobby")]), &resolve).unwrap();
    assert!(p.take().is_empty());
    // A change that nobody waits for ends it as well.
    q.hangs.store(true, Ordering::SeqCst);
    assert!(g.detach_slot(3));
    assert_eq!(q.ends.load(Ordering::SeqCst), 1);
}

#[test]
fn a_slow_program_keeps_only_those_waiting_whose_change_it_is() {
    let g = groups();
    let p = start(&g, "ins_p", 1, false);
    start(&g, "ins_a", 2, false);
    let ((asked, was_asked), (go, wait)) = (channel(), channel());
    *p.slow.lock().unwrap() = Some((asked, wait));
    std::thread::scope(|s| {
        let made = s.spawn(|| g.create(&hub("hub", "p", &[("a", "lobby"), ("b", "games")]), &resolve));
        was_asked.recv_timeout(LIMIT).unwrap();
        // Everybody else goes on: other servers start and end, other networks are made.
        start(&g, "ins_x", 3, false);
        start(&g, "ins_y", 4, false);
        g.create(&hub("other", "x", &[("y", "lobby")]), &resolve).unwrap();
        assert_eq!(g.list().len(), 2);
        assert!(g.detach_slot(4));
        // One more change to its own group, before it answered the first: that waits, and it is told of the
        // groups as they are by then.
        let more = s.spawn(|| {
            start(&g, "ins_b", 5, false);
        });
        while g.lock().attached.len() < 4 {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!made.is_finished() && !more.is_finished());
        go.send(()).unwrap();
        was_asked.recv_timeout(LIMIT).unwrap();
        go.send(()).unwrap();
        more.join().unwrap();
        made.join().unwrap().unwrap();
    });
    assert_eq!(p.take(), [list(&[(1, "a")]), list(&[(1, "a"), (2, "b")])]);
}
