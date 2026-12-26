use super::*;
use crate::net::forward::testutil::wait_until;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Records every command line; `ip netns add/del` create and remove the netns marker file, and
/// a line containing any of `fail` (or starting with one marked `^`) fails.
#[derive(Debug, Default)]
struct Fake {
    netns: PathBuf,
    log: Mutex<Vec<String>>,
    fail: Mutex<Vec<String>>,
}

impl Runner for Fake {
    fn run(&self, argv: &[&str]) -> Result<()> {
        let line = argv.join(" ");
        self.log.lock().unwrap().push(line.clone());
        let hit = |f: &String| match f.strip_prefix('^') {
            Some(p) => line.starts_with(p),
            None => line.contains(f.as_str()),
        };
        if self.fail.lock().unwrap().iter().any(hit) {
            return Err(PropelError::Internal(format!("{line} failed")));
        }
        match argv {
            ["ip", "netns", "add", ns] => std::fs::write(self.netns.join(ns), "").unwrap(),
            ["ip", "netns", "del", ns] => {
                let _ = std::fs::remove_file(self.netns.join(ns));
            }
            _ => {}
        }
        Ok(())
    }
}

impl Fake {
    fn count(&self, needle: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }

    fn starting(&self, prefix: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with(prefix))
            .count()
    }

    fn clear(&self) {
        self.log.lock().unwrap().clear();
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    lock_dir: PathBuf,
    runner: Arc<Fake>,
    released: Arc<AtomicUsize>,
    net: SlotNet,
    ports_ahead: bool,
    _ports: crate::fsx::FileLock,
}

/// Ports a fixture may have, 200 (10 slots) each, all in 19200–25199 or 26700–32699: below Linux's ephemeral
/// range (32768–60999), and around the ports of a Minecraft server or of Propel daemons on the same machine
/// (25565 on). A fixture port in either could already be some other test's `bind(:0)` or outgoing connection,
/// or a slot, and that slot couldn't be used.
const PORT_BASES: u16 = 60;

fn port_base_of(k: u16) -> u16 {
    19_200 + k * 200 + if k < PORT_BASES / 2 { 0 } else { 1_500 }
}

/// Ports that only this fixture has, for as long as it lives: not another one's in this process nor in a test
/// run beside it, which the lock keeps off, nor those of a server or a daemon on this machine.
pub(in crate::daemon) fn ports() -> (u16, crate::fsx::FileLock) {
    // (The pool's own look, so that it waits for a copy of these.)
    let free = |port| forward::is_free(Ipv4Addr::LOCALHOST, port);
    // (Another user's file in a shared directory can't be opened.)
    #[cfg(unix)]
    // SAFETY: no preconditions.
    let user = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let user = 0;
    let own = |k| {
        let base = port_base_of(k);
        let lock = std::env::temp_dir().join(format!("propel-test-ports-{user}-{base}"));
        let lock = crate::fsx::try_lock_file(&lock).unwrap()?;
        (base..base + 200).all(free).then_some((base, lock))
    };
    let until = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(got) = (0..PORT_BASES).find_map(own) {
            return got;
        }
        assert!(
            std::time::Instant::now() < until,
            "no ports are free for a fixture"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn fixture_ports_stay_below_the_ephemeral_range_and_apart() {
    let bases: Vec<u16> = (0..PORT_BASES).map(port_base_of).collect();
    for b in &bases {
        assert!((19_200..=32_768 - 200).contains(b), "{b}");
        assert!(!(25_565 - 199..26_700).contains(b), "{b}");
    }
    assert!(bases.windows(2).all(|w| w[1] - w[0] >= 200), "{bases:?}");
    let (a, b) = (ports(), ports());
    assert_ne!(a.0, b.0);
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let netns = dir.path().join("netns");
        std::fs::create_dir_all(&netns).unwrap();
        let (port_base, ports) = ports();
        Fx {
            lock_dir: dir.path().join("slots"),
            runner: Arc::new(Fake {
                netns,
                ..Fake::default()
            }),
            released: Arc::new(AtomicUsize::new(0)),
            net: SlotNet {
                port_base,
                ..SlotNet::default()
            },
            ports_ahead: false,
            _ports: ports,
            _dir: dir,
        }
    }

    fn open(&self, size: usize) -> Arc<SlotPool> {
        self.open_with(size, 0)
    }

    fn open_with(&self, size: usize, max_asleep: usize) -> Arc<SlotPool> {
        let released = self.released.clone();
        SlotPool::open(
            PoolConfig {
                net: self.net,
                size,
                lock_dir: self.lock_dir.clone(),
                netns_dir: self.runner.netns.clone(),
                bind: Ipv4Addr::LOCALHOST,
                ports_ahead: self.ports_ahead,
                runner: self.runner.clone(),
                max_asleep,
            },
            Box::new(move || {
                released.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap()
    }

    fn netns(&self, n: u16) -> bool {
        self.runner.netns.join(format!("propel-s{n}")).exists()
    }
}

fn req(id: &str) -> LeaseRequest<'_> {
    LeaseRequest {
        want: None,
        id,
        egress: LaunchEgress::None,
        keep: false,
        ports: 1,
    }
}

/// `port`, open in a program that isn't Propel. (Right after the fixture's own look at it, a program that
/// another test starts may still have a copy.)
fn somebody_elses(port: u16) -> std::net::TcpListener {
    let mut l = None;
    wait_until(|| {
        l = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok();
        l.is_some()
    });
    l.unwrap()
}

/// Whether something listens on slot `n`'s host port `i`.
fn listens(fx: &Fx, n: u16, i: u16) -> bool {
    let at = (Ipv4Addr::LOCALHOST, fx.net.slot(n).unwrap().host_port(i));
    std::net::TcpStream::connect(at).is_ok()
}

#[test]
fn the_pool_skips_slots_held_elsewhere_and_locks_the_rest() {
    let fx = Fx::new();
    // Slot 0 is a build's; slot 1's first host port is someone else's.
    let s0 = fx.net.slot(0).unwrap().lock(&fx.lock_dir).unwrap();
    let s1 = fx.net.slot(1).unwrap();
    let busy = somebody_elses(s1.host_port(0));
    let pool = fx.open(2);
    assert_eq!(pool.slots(), vec![2, 3]);
    assert_eq!((pool.size(), pool.free()), (2, 2));
    // Its slots are locked against builds.
    assert!(matches!(
        fx.net.slot(3).unwrap().lock(&fx.lock_dir),
        Err(PropelError::InUse { .. })
    ));
    drop((s0, busy));
    assert!(format!("{pool:?}").contains("SlotPool"));
}

#[test]
fn a_slots_ports_are_open_only_while_an_instance_has_it() {
    let fx = Fx::new();
    let pool = fx.open_with(1, 1);
    let open = || [0, 1, 2].map(|i| listens(&fx, 0, i));
    // (A program that another test starts may have a copy for a moment.)
    let closed = || wait_until(|| open() == [false; 3]);
    assert_eq!(open(), [false; 3]);
    let two = LeaseRequest {
        ports: 2,
        ..req("ins_a")
    };
    let a = pool.lease(&two).unwrap();
    assert_eq!(open(), [true, true, false], "the ones it asked for");
    // Unused, it closes them.
    drop(a);
    closed();
    // Between a reset's two VMs they stay open, and close if the second never comes.
    let a = pool.lease(&two).unwrap();
    let r = pool.reserve(0, "ins_b", "ins_a").unwrap();
    end_vm(a);
    assert_eq!(open(), [true, true, false]);
    drop(r);
    closed();
    // So they do while an instance keeps the slot asleep.
    let a = pool.lease(&LeaseRequest { keep: true, ..two }).unwrap();
    end_vm(a);
    assert_eq!(open(), [true, true, false]);
    pool.unkeep(0, "ins_a");
    closed();
}

#[test]
fn a_pool_that_opens_ports_ahead_has_them_all_open_as_long_as_it_has_the_slot() {
    let fx = Fx {
        ports_ahead: true,
        ..Fx::new()
    };
    let last = crate::net::slots::PORTS_PER_SLOT - 1;
    // It takes no slot with a port that something else has.
    let busy = somebody_elses(fx.net.slot(0).unwrap().host_port(last));
    let pool = fx.open_with(1, 1);
    assert_eq!(pool.slots(), vec![1]);
    drop(busy);
    let open = || [0, last].map(|i| listens(&fx, 1, i));
    assert_eq!(open(), [true; 2], "before anybody has it");
    let a = pool.lease(&req("ins_a")).unwrap();
    assert_eq!(open(), [true; 2]);
    end_vm(a);
    assert_eq!(open(), [true; 2]);
    pool.teardown();
    wait_until(|| open() == [false; 2]);
}

#[test]
fn a_lease_passes_over_slots_whose_ports_something_else_opened() {
    let fx = Fx::new();
    let taken = |n: u16, i: u16| somebody_elses(fx.net.slot(n).unwrap().host_port(i));
    let pool = fx.open_with(2, 1);
    let two = |id| LeaseRequest { ports: 2, ..req(id) };
    let _busy = (taken(0, 0), taken(1, 1));
    // Slot 1's second port only bothers who needs two; past both, the pool takes another slot.
    assert_eq!(pool.lease(&req("ins_a")).unwrap().slot.n, 1);
    let a = pool.lease(&two("ins_a")).unwrap();
    assert_eq!((a.slot.n, pool.slots()), (2, vec![0, 1, 2]));
    // Those it can't use don't count for how many it may take.
    let b = pool.lease(&two("ins_b")).unwrap();
    assert_eq!((b.slot.n, pool.slots()), (3, vec![0, 1, 2, 3]));
    drop(b);
    // With no more to take, the error says what is in the way.
    pool.adopt(3, "ins_c", 1).unwrap();
    pool.adopt(4, "ins_d", 1).unwrap();
    let e = pool.lease(&two("ins_b")).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert!(
        e.to_string().contains("host ports of the free ones, [0, 1]"),
        "{e}"
    );
    // A slot asked for by number isn't swapped for another.
    let e = pool
        .lease(&LeaseRequest {
            want: Some(0),
            ..req("ins_b")
        })
        .unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
    assert_eq!(pool.used(), 1);
}

#[test]
fn warming_builds_every_slot_and_a_lease_reuses_it() {
    let fx = Fx::new();
    let pool = fx.open(2);
    let before = Arc::new(Mutex::new(Vec::new()));
    let b = before.clone();
    let r = fx.runner.clone();
    pool.before_release(Box::new(move |n| {
        // Before the slot forgets its guest: network groups' rules come down first.
        assert_eq!(r.count("conntrack -F"), b.lock().unwrap().len());
        b.lock().unwrap().push(n);
        true
    }));
    // Set once.
    pool.before_release(Box::new(|_| panic!("replaced")));
    pool.warm();
    assert!(fx.netns(0) && fx.netns(1));
    assert_eq!(fx.runner.count("netns add"), 2);
    fx.runner.clear();

    let a = pool.lease(&req("ins_a")).unwrap();
    assert_eq!(a.slot.n, 0);
    assert_eq!(fx.runner.count("netns add"), 0, "built already");
    assert_eq!(fx.runner.count("route"), 0, "egress none is how a slot is built");
    assert_eq!(pool.free(), 1);
    assert!(format!("{a:?}").contains("slot: 0"));
    let (slot, f, release) = a.into_parts();
    assert_eq!(slot.n, 0);
    f.starting(std::time::Instant::now() + Duration::from_secs(1));
    release(Some(f));
    assert_eq!(fx.runner.count("conntrack -F"), 1, "the next guest starts clean");
    assert_eq!(fx.released.load(Ordering::SeqCst), 1);
    assert_eq!(pool.free(), 2);
    // A lease dropped unused goes back too, quietly: its admission is the one that failed.
    drop(pool.lease(&req("ins_b")).unwrap());
    assert_eq!(fx.released.load(Ordering::SeqCst), 1);
    assert_eq!(pool.free(), 2);
    assert_eq!(*before.lock().unwrap(), [0, 0]);
}

#[test]
fn a_slot_whose_group_rules_may_still_be_up_is_torn_down_and_rebuilt() {
    let fx = Fx::new();
    let pool = fx.open(1);
    pool.before_release(Box::new(|_| false));
    pool.warm();
    fx.runner.clear();
    drop(pool.lease(&req("ins_a")).unwrap());
    // Not merely released (its conntrack table flushed): the netns goes, rules and all.
    assert!(!fx.netns(0));
    assert_eq!(fx.runner.count("conntrack -F"), 0);
    assert_eq!(fx.runner.count("netns del"), 1);
    assert_eq!(pool.free(), 1);
    fx.runner.clear();
    drop(pool.lease(&req("ins_b")).unwrap());
    assert_eq!(fx.runner.count("netns add"), 1, "rebuilt before its next guest");
}

#[test]
fn a_cold_or_vanished_slot_is_built_on_lease_and_egress_switches_only_on_change() {
    let fx = Fx::new();
    let pool = fx.open(1);
    let nat = LeaseRequest {
        egress: LaunchEgress::Nat,
        ..req("ins_a")
    };
    let a = pool.lease(&nat).unwrap();
    assert!(fx.netns(0), "built on the spot");
    assert_eq!(fx.runner.starting("sysctl"), 1, "host nat once");
    assert_eq!(fx.runner.count("route replace default"), 1);
    drop(a);
    fx.runner.clear();
    drop(pool.lease(&nat).unwrap());
    assert_eq!(fx.runner.count("route"), 0, "unchanged");
    std::fs::remove_file(fx.runner.netns.join("propel-s0")).unwrap();
    fx.runner.clear();
    drop(pool.lease(&nat).unwrap());
    assert_eq!(fx.runner.count("netns add"), 1, "vanished: rebuilt");
    assert_eq!(fx.runner.starting("sysctl"), 0, "host nat is in place");
    assert_eq!(fx.runner.count("route replace default"), 1);
    fx.runner.clear();
    drop(pool.lease(&req("ins_c")).unwrap());
    assert_eq!(fx.runner.count("route flush"), 1);
}

#[test]
fn a_failed_build_or_egress_switch_leaves_the_slot_free_and_unknown() {
    let fx = Fx::new();
    let pool = fx.open(1);
    fx.runner.fail.lock().unwrap().push("netns add".into());
    pool.warm();
    assert!(!fx.netns(0));
    let e = pool.lease(&req("ins_a")).unwrap_err();
    assert!(e.to_string().contains("netns add"), "{e}");
    assert_eq!(pool.free(), 1);
    fx.runner.fail.lock().unwrap().clear();
    fx.runner.fail.lock().unwrap().push("route replace".into());
    let nat = LeaseRequest {
        egress: LaunchEgress::Nat,
        ..req("ins_a")
    };
    assert!(pool.lease(&nat).is_err());
    assert_eq!(pool.free(), 1);
    fx.runner.fail.lock().unwrap().clear();
    fx.runner.clear();
    drop(pool.lease(&nat).unwrap());
    assert_eq!(
        fx.runner.count("route replace default"),
        1,
        "retried: the route was unknown"
    );
    // Host nat that fails is retried by the next nat lease.
    let fx = Fx::new();
    let pool = fx.open(1);
    fx.runner.fail.lock().unwrap().push("^sysctl".into());
    assert!(pool.lease(&nat).is_err());
    fx.runner.fail.lock().unwrap().clear();
    drop(pool.lease(&nat).unwrap());
    assert_eq!(fx.runner.starting("sysctl"), 2);
}

#[test]
fn a_full_pool_is_capacity_exhausted() {
    let fx = Fx::new();
    let pool = fx.open(1);
    let _a = pool.lease(&req("ins_a")).unwrap();
    let e = pool.lease(&req("ins_b")).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert!(e.to_string().contains("all 1 of this daemon's slots"), "{e}");
}

#[test]
fn a_reset_keeps_its_slot_against_everyone_else() {
    let fx = Fx::new();
    let pool = fx.open(2);
    pool.warm();
    let old = pool.lease(&req("ins_old")).unwrap();
    let r = pool.reserve(0, "ins_new", "ins_old").unwrap();
    assert_eq!(r.slot, 0);
    assert!(matches!(
        pool.reserve(0, "ins_x", "ins_old"),
        Err(PropelError::InUse { .. })
    ));
    assert!(matches!(
        pool.reserve(9, "ins_x", "ins_old"),
        Err(PropelError::InvalidArgument(_))
    ));
    drop(old);
    assert_eq!(pool.free(), 1, "reserved, not free");
    // Others get the other slot, or nothing.
    let other = pool.lease(&req("ins_x")).unwrap();
    assert_eq!(other.slot.n, 1);
    assert_eq!(
        pool.lease(&req("ins_y")).unwrap_err().code(),
        propel_proto::ErrorCode::CapacityExhausted
    );
    let want0 = |id| LeaseRequest {
        want: Some(0),
        ..req(id)
    };
    assert!(matches!(
        pool.lease(&want0("ins_y")),
        Err(PropelError::InUse { .. })
    ));
    let new = pool.lease(&want0("ins_new")).unwrap();
    assert_eq!(new.slot.n, 0);
    drop(r);
    assert!(matches!(
        pool.lease(&want0("ins_y")),
        Err(PropelError::InUse { .. })
    ));
    drop(new);
    assert_eq!(pool.lease(&want0("ins_y")).unwrap().slot.n, 0);
    let bad = LeaseRequest {
        want: Some(7),
        ..req("ins_y")
    };
    assert!(matches!(pool.lease(&bad), Err(PropelError::InvalidArgument(_))));
}

#[test]
fn a_lapsed_reservation_frees_the_slot() {
    let fx = Fx::new();
    let pool = fx.open(1);
    let r = pool.reserve(0, "ins_new", "ins_a").unwrap();
    assert_eq!(pool.free(), 0);
    let before = fx.released.load(Ordering::SeqCst);
    drop(r);
    assert_eq!(pool.free(), 1);
    assert_eq!(fx.released.load(Ordering::SeqCst), before + 1, "waiters retry");
}

#[test]
fn a_lease_waits_for_a_slot_being_built_and_for_its_reserved_slot() {
    let fx = Fx::new();
    let pool = fx.open(1);
    // Mark the slot as being built, then finish "building" it from another thread.
    pool.lock().entries[0].built = Built::Warming;
    let p = pool.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        p.set(0, Built::Yes, Some(LaunchEgress::None));
        p.cv.notify_all();
    });
    let a = pool.lease(&req("ins_a")).unwrap();
    t.join().unwrap();
    // A reset's lease of its own reserved slot waits for the old instance to let go.
    let r = pool.reserve(0, "ins_new", "ins_a").unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(a);
    });
    let new = pool
        .lease(&LeaseRequest {
            want: Some(0),
            ..req("ins_new")
        })
        .unwrap();
    t.join().unwrap();
    drop((new, r));
}

#[test]
fn closing_fails_waiters_and_teardown_removes_free_slots() {
    let fx = Fx::new();
    let pool = fx.open(2);
    pool.warm();
    pool.lock().entries[1].built = Built::Warming;
    let a = pool.lease(&req("ins_a")).unwrap();
    let p = pool.clone();
    let waiter = std::thread::spawn(move || p.lease(&req("ins_b")).map(|_| ()));
    std::thread::sleep(Duration::from_millis(50));
    pool.close();
    let e = waiter.join().unwrap().unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::DaemonUnreachable);
    assert!(pool.lease(&req("ins_c")).is_err());
    pool.lock().entries[1].built = Built::Yes;
    drop(a);
    pool.teardown();
    assert!(!fx.netns(0) && !fx.netns(1));
    assert_eq!(pool.free(), 0, "nothing to lease after teardown");
    // The ports are closed (once a child another test forks meanwhile has exec'd, closing its
    // inherited copy of the listener).
    let port = fx.net.slot(0).unwrap().host_port(0);
    crate::net::forward::testutil::wait_until(|| {
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
    });
}

#[test]
fn a_slot_range_that_runs_out_gives_a_smaller_pool() {
    let fx = Fx::new();
    let net = SlotNet {
        port_base: u16::MAX - 2 * crate::net::slots::PORTS_PER_SLOT + 1,
        ..SlotNet::default()
    };
    let pool = SlotPool::open(
        PoolConfig {
            net,
            size: 8,
            lock_dir: fx.lock_dir.clone(),
            netns_dir: fx.runner.netns.clone(),
            bind: Ipv4Addr::LOCALHOST,
            ports_ahead: false,
            runner: fx.runner.clone(),
            max_asleep: 0,
        },
        Box::new(|| {}),
    )
    .unwrap();
    assert!(pool.size() <= 2);
}

#[test]
fn a_stopped_lease_stops_waiting() {
    let fx = Fx::new();
    let pool = fx.open(1);
    pool.lock().entries[0].built = Built::Warming;
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (p, f) = (pool.clone(), flag.clone());
    let t = std::thread::spawn(move || crate::boot::with_cancel(f, || p.lease(&req("ins_a")).map(|_| ())));
    std::thread::sleep(Duration::from_millis(80));
    flag.store(true, Ordering::SeqCst);
    let e = t.join().unwrap().unwrap_err();
    assert!(e.to_string().contains("while waiting for a network slot"), "{e}");
}

#[test]
fn a_reservation_survives_its_instances_retry() {
    let fx = Fx::new();
    let pool = fx.open(2);
    let r = pool.reserve(1, "ins_new", "ins_old").unwrap();
    let want1 = LeaseRequest {
        want: Some(1),
        ..req("ins_new")
    };
    drop(pool.lease(&want1).unwrap());
    // Still its: a retry leases it again, and no one else can.
    assert_eq!(pool.free(), 1);
    let again = pool.lease(&want1).unwrap();
    assert_eq!(again.slot.n, 1);
    drop((again, r));
    assert_eq!(pool.free(), 2);
}

/// A reset into another snapshot: its server may have more ports than the one before it.
#[cfg(unix)]
#[test]
fn a_successors_further_ports_are_opened_ahead_and_a_taken_one_refuses_it() {
    use crate::mc::handshake::wire::login;
    use crate::net::forward::testutil::{FakePaper, connect_with, expect_welcome, join, wait_until};
    use std::net::{SocketAddr, TcpListener};
    use std::time::Instant;

    let fx = Fx::new();
    let pool = fx.open(1);
    pool.warm();
    let slot = fx.net.slot(0).unwrap();
    let at = |i| SocketAddr::from((Ipv4Addr::LOCALHOST, slot.host_port(i)));
    let of = |id, ports| LeaseRequest {
        want: Some(0),
        ports,
        ..req(id)
    };
    let (_, f, release) = pool.lease(&of("ins_a", 1)).unwrap().into_parts();
    let paper_a = FakePaper::start();
    f.live(vec![Some(paper_a.addr)]);
    let _steve = join(&f, &paper_a, 777, "localhost", "Steve");

    // Another program has the third port. Refused by its name, and nothing of the old server's changed.
    let theirs = TcpListener::bind(at(2)).unwrap();
    let r = pool.reserve(0, "ins_b", "ins_a").unwrap();
    let e = pool
        .prepare(&r, &[25565, 8123, 8124], LaunchEgress::None)
        .unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InUse, "{e}");
    let which = format!("host port \"{}\" is in use by another program", at(2).port());
    assert!(e.to_string().starts_with(&which), "{e}");
    assert!(e.to_string().contains("needs it for its port 8124"), "{e}");
    drop(r);
    wait_until(|| forward::is_free(Ipv4Addr::LOCALHOST, at(1).port()));
    assert_eq!(f.players().len(), 1);
    drop(theirs);

    // Opened, for as long as the slot is reserved.
    let r = pool.reserve(0, "ins_b", "ins_a").unwrap();
    pool.prepare(&r, &[25565, 8123, 8124], LaunchEgress::None)
        .unwrap();
    assert!(TcpListener::bind(at(1)).is_err() && TcpListener::bind(at(2)).is_err());
    drop(r);
    wait_until(|| [1, 2].map(|i| forward::is_free(Ipv4Addr::LOCALHOST, at(i).port())) == [true; 2]);

    // The successor gets them, and the players that are held for it.
    let r = pool.reserve(0, "ins_b", "ins_a").unwrap();
    pool.prepare(&r, &[25565, 8123, 8124], LaunchEgress::None)
        .unwrap();
    r.gate.draining(Instant::now() + Duration::from_secs(30));
    let mut back = connect_with(at(0), &login(777, "localhost", at(0).port(), 3, "Steve"));
    r.gate.hand_off(Instant::now() + Duration::from_secs(30));
    f.release();
    release(Some(f));
    let (_, f, release) = pool.lease(&of("ins_b", 3)).unwrap().into_parts();
    assert_eq!(f.addrs(), [at(0), at(1), at(2)]);
    let paper_b = FakePaper::start();
    f.live(vec![Some(paper_b.addr), None, None]);
    drop(r);
    expect_welcome(&mut back);

    // Fewer: nothing is opened, and nothing is closed under the players that are held.
    let r = pool.reserve(0, "ins_c", "ins_b").unwrap();
    pool.prepare(&r, &[25565], LaunchEgress::None).unwrap();
    f.release();
    release(Some(f));
    let c = pool.lease(&of("ins_c", 1)).unwrap();
    assert_eq!(pool.lock().entries[0].lent, 3);
    drop((c, r));
}

/// What `Held::drop` does with a pooled slot: release the gate, then hand the slot back.
fn tear_down(lease: Lease) {
    let (_, f, release) = lease.into_parts();
    f.release();
    release(Some(f));
}

// The forwarders run in the Linux daemon; Windows' loopback reports a peer's close differently.
#[cfg(unix)]
#[test]
fn a_zero_kick_reset_keeps_the_slots_gate_for_the_next_instance_and_a_kill_idles_it() {
    use crate::daemon::handoff;
    use crate::mc::handshake::wire::login;
    use crate::net::forward::Gate;
    use crate::net::forward::testutil::{FakePaper, connect_with, eof, expect_welcome, join, wait_until};
    use std::time::Instant;

    let fx = Fx::new();
    let pool = fx.open(1);
    pool.warm();
    let want0 = |id| LeaseRequest {
        want: Some(0),
        ..req(id)
    };
    let hold = || Instant::now() + Duration::from_secs(10);
    let port = fx.net.slot(0).unwrap().host_port(0);
    let addr = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));

    // A normal kill: the old instance's teardown idles the gate.
    let a = pool.lease(&want0("ins_a")).unwrap();
    let gate = pool.reserve(0, "ins_probe", "ins_a").unwrap().gate.clone();
    gate.starting(Instant::now() + Duration::from_secs(30));
    tear_down(a);
    assert_eq!(gate.gate(), Gate::Idle);

    // Reset with a player connected (happy path).
    let paper_a = FakePaper::start();
    let a = pool.lease(&want0("ins_a")).unwrap();
    let (_, f, release) = a.into_parts();
    f.live(vec![Some(paper_a.addr)]);
    let mut steve = Some(join(&f, &paper_a, 777, "localhost", "Steve"));
    let reserved = pool.reserve(0, "ins_b", "ins_a").unwrap();
    let mut back = None;
    let h = handoff::drain(
        &reserved.gate,
        Some(crate::mc::handshake::TRANSFER_NAMESPACED),
        |lines| {
            assert_eq!(lines, [format!("minecraft:transfer localhost {port} Steve")]);
            back = Some(connect_with(addr, &login(777, "localhost", port, 3, "Steve")));
            steve = None;
            lines.len()
        },
        Duration::from_secs(5),
        hold(),
    )
    .handoff
    .unwrap();
    // Kill A: its teardown keeps the reconnect held, and the slot goes to B alone.
    f.release();
    release(Some(f));
    assert!(matches!(gate.gate(), Gate::Starting { .. }) && gate.handed_off());
    wait_until(|| gate.sessions() == 1);
    assert!(pool.lease(&want0("ins_x")).is_err());
    let b = pool.lease(&want0("ins_b")).unwrap();
    let (_, fb, release_b) = b.into_parts();
    fb.starting(Instant::now() + Duration::from_secs(30));
    let paper_b = FakePaper::start();
    fb.live(vec![Some(paper_b.addr)]);
    // B is live: its reservation has done its job and lapses without touching the gate.
    drop(reserved);
    assert!(matches!(gate.gate(), Gate::Live { .. }));
    assert_eq!(paper_b.prefix(), login(777, "localhost", port, 2, "Steve"));
    let mut back = back.unwrap();
    expect_welcome(&mut back);
    assert_eq!(h.done().transferred, 1);
    assert_eq!(gate.players().len(), 1);

    // A stale reset of A (B holds the slot now) is refused before it touches B's gate.
    let e = pool.reserve(0, "ins_stale", "ins_a").unwrap_err();
    assert!(
        matches!(e, PropelError::InUse { ref dependents, .. } if dependents == &["ins_b"]),
        "{e:?}"
    );
    assert!(matches!(gate.gate(), Gate::Live { .. }));

    // Reset again, and the new instance's restore fails: everything held is closed.
    let _steve2 = back;
    let reserved = pool.reserve(0, "ins_c", "ins_b").unwrap();
    let mut held = None;
    let h = handoff::drain(
        &reserved.gate,
        Some(crate::mc::handshake::TRANSFER_NAMESPACED),
        |lines| {
            held = Some(connect_with(addr, &login(777, "localhost", port, 3, "Steve")));
            lines.len()
        },
        Duration::from_millis(100),
        hold(),
    )
    .handoff
    .unwrap();
    fb.release();
    release_b(Some(fb));
    let c = pool.lease(&want0("ins_c")).unwrap();
    drop(c); // the failed admission/restore hands the slot back, still handed off
    assert!(gate.handed_off());
    let mut held = held.unwrap();
    wait_until(|| gate.sessions() == 1);
    drop(h);
    drop(reserved);
    assert!(eof(&mut held));
    assert_eq!(gate.gate(), Gate::Idle);
    wait_until(|| gate.sessions() == 0);
}

/// The reset's thread may not have dropped its `Handoff` yet when the new instance's thread
/// lets the reservation lapse: the lapse itself idles the hand-off, before any other spawn can
/// lease the slot and be handed the held clients.
#[test]
fn a_lapsed_reservation_idles_a_hand_off_nobody_took() {
    use crate::mc::handshake::wire::login;
    use crate::net::forward::Gate;
    use crate::net::forward::testutil::{connect_with, eof, wait_until};
    use std::time::Instant;

    let fx = Fx::new();
    let pool = fx.open(1);
    pool.warm();
    let port = fx.net.slot(0).unwrap().host_port(0);
    let a = pool.lease(&req("ins_a")).unwrap();
    let reserved = pool.reserve(0, "ins_b", "ins_a").unwrap();
    let gate = reserved.gate.clone();
    gate.hand_off(Instant::now() + Duration::from_secs(30));
    let mut held = connect_with(
        std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        &login(777, "localhost", port, 3, "Steve"),
    );
    wait_until(|| gate.sessions() == 1);
    tear_down(a);
    assert!(gate.handed_off());
    drop(reserved);
    assert!(!gate.handed_off() && gate.gate() == Gate::Idle);
    assert!(eof(&mut held));
    let x = pool.lease(&req("ins_x")).unwrap();
    assert!(!gate.handed_off(), "nothing handed to an unrelated spawn");
    drop(x);
}

fn keep(id: &str) -> LeaseRequest<'_> {
    LeaseRequest {
        keep: true,
        ..req(id)
    }
}

fn sleep_gate() -> Arc<crate::net::forward::Sleep> {
    Arc::new(crate::net::forward::Sleep::new(
        &crate::mc::handshake::placeholder_status("asleep"),
        &propel_proto::api::WakePolicy::default(),
        Arc::new(|_: &str| crate::net::forward::WakeDecision::Waking),
    ))
}

/// A VM in a leased slot ends (its instance hands the slot back).
fn end_vm(l: Lease) -> u16 {
    let (slot, f, release) = l.into_parts();
    release(Some(f));
    slot.n
}

#[test]
fn a_kept_slot_outlives_its_vm_and_becomes_the_gateway() {
    let fx = Fx::new();
    let pool = fx.open_with(1, 2);
    // Dropped unused, a lease that would have kept the slot doesn't.
    drop(pool.lease(&keep("ins_a")).unwrap());
    assert_eq!((pool.free(), pool.asleep()), (1, 0));
    let n = end_vm(pool.lease(&keep("ins_a")).unwrap());
    assert_eq!((pool.free(), pool.asleep(), pool.used()), (0, 1, 0));
    // Nobody else may lease it, not even by number; the running cap counts VMs, so the pool
    // grows a slot for the next spawn.
    assert!(matches!(
        pool.lease(&LeaseRequest {
            want: Some(n),
            ..req("ins_b")
        }),
        Err(PropelError::InUse { .. })
    ));
    let b = pool.lease(&req("ins_b")).unwrap();
    assert_eq!((b.slot.n, pool.size(), pool.used()), (1, 2, 1));
    // At the cap, a spawn is refused and the message says what sleeps.
    let e = pool.lease(&req("ins_c")).unwrap_err();
    assert!(
        e.to_string().contains("1 more answer for asleep instances"),
        "{e}"
    );
    // The gateway: asleep on its slot, at the forwarder's address.
    let addr = pool.sleep(n, "ins_a", sleep_gate()).unwrap();
    assert_eq!(
        addr,
        format!("127.0.0.1:{}", fx.net.slot(n).unwrap().host_port(0))
    );
    let gate = pool.gate(n).unwrap();
    assert!(matches!(gate.gate(), crate::net::forward::Gate::Sleeping(_)));
    assert!(pool.gate(99).is_none());
    // Only its keeper may make it a gateway, and not while its VM runs.
    assert!(pool.sleep(n, "ins_x", sleep_gate()).is_err());
    assert!(pool.sleep(b.slot.n, "ins_b", sleep_gate()).is_err());
    drop(b);
    // Its wake leases it again (a VM: under the cap), keeping it.
    let w = pool
        .lease(&LeaseRequest {
            want: Some(n),
            ..keep("ins_a")
        })
        .unwrap();
    assert!(
        matches!(
            pool.gate(n).unwrap().gate(),
            crate::net::forward::Gate::Sleeping(_)
        ),
        "the wake's restore takes the gate"
    );
    assert_eq!(end_vm(w), n);
    assert_eq!(pool.asleep(), 1, "still kept after its VM");
    // Killed: idle and free again.
    let released = fx.released.load(Ordering::SeqCst);
    pool.unkeep(n, "ins_x"); // not its keeper: a no-op
    assert_eq!(pool.asleep(), 1);
    pool.unkeep(n, "ins_a");
    assert_eq!((pool.asleep(), pool.free()), (0, 2));
    assert_eq!(pool.gate(n).unwrap().gate(), crate::net::forward::Gate::Idle);
    assert_eq!(fx.released.load(Ordering::SeqCst), released + 1);
}

#[test]
fn a_kept_slot_whose_vm_runs_is_unkept_when_it_ends() {
    let fx = Fx::new();
    let pool = fx.open_with(1, 1);
    let l = pool.lease(&keep("ins_a")).unwrap();
    // Killed while its VM runs: the gate stays its VM's until the VM ends.
    pool.unkeep(l.slot.n, "ins_a");
    assert_eq!(pool.used(), 1);
    end_vm(l);
    assert_eq!((pool.asleep(), pool.free()), (0, 1));
}

#[test]
fn past_max_asleep_a_gateway_is_refused_and_its_slot_let_go() {
    let fx = Fx::new();
    let pool = fx.open_with(2, 1);
    let a = end_vm(pool.lease(&keep("ins_a")).unwrap());
    let b = end_vm(pool.lease(&keep("ins_b")).unwrap());
    pool.sleep(a, "ins_a", sleep_gate()).unwrap();
    // Again on the same slot is fine (a policy change).
    pool.sleep(a, "ins_a", sleep_gate()).unwrap();
    let e = pool.sleep(b, "ins_b", sleep_gate()).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert!(e.to_string().contains("--max-asleep"), "{e}");
    assert_eq!(pool.asleep(), 1);
    assert_eq!(pool.gate(b).unwrap().gate(), crate::net::forward::Gate::Idle);
    // The pool never grows past size + max_asleep: with one asleep, two VMs fit.
    let x = pool.lease(&req("ins_x")).unwrap();
    let y = pool.lease(&req("ins_y")).unwrap();
    assert_eq!(pool.size(), 3);
    assert_eq!(
        pool.lease(&req("ins_z")).unwrap_err().code(),
        propel_proto::ErrorCode::CapacityExhausted
    );
    drop((x, y));
}

#[test]
fn wake_counters_belong_to_the_slots_keeper() {
    let fx = Fx::new();
    let pool = fx.open_with(2, 1);
    let a = end_vm(pool.lease(&keep("ins_a")).unwrap());
    let b = end_vm(pool.lease(&keep("ins_b")).unwrap());
    // B's gateway wakes once (a login), so its gate is waking, not asleep.
    let addr = pool.sleep(b, "ins_b", sleep_gate()).unwrap();
    let mut c = crate::net::forward::testutil::connect_with(
        addr.parse().unwrap(),
        &crate::mc::handshake::wire::login(777, "localhost", 1, 2, "Alice"),
    );
    let g = pool.gate(b).unwrap();
    let t = std::time::Instant::now();
    while g.wake_stats().count == 0 {
        assert!(t.elapsed() < Duration::from_secs(5), "the login never woke it");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Only its keeper reads them.
    assert_eq!(pool.kept_gate(b, "ins_b").unwrap().wake_stats().count, 1);
    assert!(pool.kept_gate(b, "ins_a").is_none());
    assert!(pool.kept_gate(99, "ins_b").is_none());
    // A sleeps; B's gateway again, now past --max-asleep: refused, its counters gone with it.
    pool.sleep(a, "ins_a", sleep_gate()).unwrap();
    assert!(pool.sleep(b, "ins_b", sleep_gate()).is_err());
    assert_eq!(g.wake_stats().count, 0);
    assert!(pool.kept_gate(b, "ins_b").is_none());
    let _ = c.shutdown(std::net::Shutdown::Both);
    let _ = std::io::Read::read(&mut c, &mut [0; 64]);
}

#[test]
fn a_restarted_daemon_adopts_the_slots_its_sleepers_had() {
    let fx = Fx::new();
    let pool = fx.open_with(1, 2);
    // A slot the pool holds already, and one beyond it.
    pool.adopt(0, "ins_a", 1).unwrap();
    pool.adopt(5, "ins_b", 2).unwrap();
    assert_eq!(pool.slots(), vec![0, 5]);
    pool.sleep(5, "ins_b", sleep_gate()).unwrap();
    assert!(listens(&fx, 5, 0) && listens(&fx, 5, 1) && !listens(&fx, 5, 2));
    pool.adopt(5, "ins_b", 2).unwrap(); // its own: fine
    pool.adopt(5, "ins_b", 3).unwrap(); // with one more port
    assert!(listens(&fx, 5, 0) && listens(&fx, 5, 2));
    // One whose port something else has says so.
    let busy = somebody_elses(fx.net.slot(6).unwrap().host_port(0));
    let e = pool.adopt(6, "ins_c", 1).unwrap_err();
    assert!(
        e.to_string().contains("whatever holds one of its host ports"),
        "{e}"
    );
    drop(busy);
    assert!(matches!(
        pool.adopt(5, "ins_c", 1),
        Err(PropelError::InUse { .. })
    ));
    // A slot locked by something else (a build) can't be adopted.
    let _held = fx.net.slot(7).unwrap().lock(&fx.lock_dir).unwrap();
    assert!(matches!(
        pool.adopt(7, "ins_c", 1),
        Err(PropelError::InUse { .. })
    ));
    // A slot leased by a VM is someone else's.
    pool.unkeep(0, "ins_a");
    let l = pool.lease(&req("ins_d")).unwrap();
    assert!(matches!(
        pool.adopt(l.slot.n, "ins_a", 1),
        Err(PropelError::InUse { .. })
    ));
    drop(l);
}
