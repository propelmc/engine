use super::*;

/// An echo server that prefixes every reply with its tag.
fn echo(tag: &'static str) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut c = c;
                let mut buf = [0u8; 1024];
                while let Ok(n) = c.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut out = tag.as_bytes().to_vec();
                    out.extend_from_slice(&buf[..n]);
                    if c.write_all(&out).is_err() {
                        break;
                    }
                }
            });
        }
    });
    a
}

fn roundtrip(addr: SocketAddr, msg: &str) -> io::Result<String> {
    let mut c = TcpStream::connect(addr)?;
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    c.write_all(msg.as_bytes())?;
    let mut buf = vec![0u8; 256];
    let n = c.read(&mut buf)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
    }
    Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// The client sees a close (EOF or reset) without any data.
fn closed(addr: SocketAddr) -> bool {
    roundtrip(addr, "x").is_err()
}

#[test]
fn idle_closes_live_proxies_and_unused_ports_close() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0, 0]).unwrap();
    let [a0, a1] = [f.addrs()[0], f.addrs()[1]];
    assert_ne!(a0.port(), 0);
    assert_eq!(f.gate(), Gate::Idle);
    assert!(format!("{f:?}").contains("Idle"));
    assert!(closed(a0));
    f.live(vec![Some(echo("A:"))]);
    assert_eq!(roundtrip(a0, "hi").unwrap(), "A:hi");
    assert!(closed(a1), "a port without a target closes");
    wait_until(|| f.stats().refused == 2 && f.stats().proxied == 1);
    assert_eq!(f.stats().accepted, 3);
}

#[test]
fn a_gate_outlives_what_listens_for_it() {
    let gate = GateHandle::new(Options::RAW);
    let f = Forwarder::listen(&gate, Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let a = f.addrs()[0];
    gate.live(vec![Some(echo("E:"))]);
    assert_eq!(roundtrip(a, "1").unwrap(), "E:1");
    drop(f);
    assert_eq!(gate.gate(), Gate::Idle);
    assert!(TcpStream::connect(a).is_err());
    let f = Forwarder::listen(&gate, Ipv4Addr::LOCALHOST, &[0]).unwrap();
    gate.live(vec![Some(echo("F:"))]);
    assert_eq!(roundtrip(f.addrs()[0], "2").unwrap(), "F:2");
}

#[test]
fn what_an_idled_gate_held_never_reaches_the_next_instance() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let a = f.addrs()[0];
    f.starting(Instant::now() + Duration::from_secs(10));
    let held = std::thread::spawn(move || closed(a));
    wait_until(|| f.sessions() == 1);
    std::thread::sleep(Duration::from_millis(50));
    // Sooner than the held connection's thread can look.
    f.idle();
    f.live(vec![Some(echo("G:"))]);
    assert!(held.join().unwrap());
}

#[test]
fn who_came_for_one_instance_and_says_so_only_later_never_reaches_the_next() {
    let f = game(1);
    f.live(vec![Some(echo("G:"))]);
    let a = f.addrs()[0];
    let mut c = TcpStream::connect(a).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    wait_until(|| f.stats().accepted == 1);
    f.idle();
    f.live(vec![Some(echo("H:"))]);
    c.write_all(&login(777, "localhost", a.port(), 2, "Late"))
        .unwrap();
    assert!(eof(&mut c));
    wait_until(|| f.stats().refused == 1);
    assert_eq!(f.stats().proxied, 0);
}

#[test]
fn starting_holds_connections_until_live() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let a = f.addrs()[0];
    f.starting(Instant::now() + Duration::from_secs(10));
    let t = std::thread::spawn(move || roundtrip(a, "early"));
    wait_until(|| f.stats().accepted == 1);
    std::thread::sleep(Duration::from_millis(50));
    assert!(!t.is_finished(), "held while starting");
    f.live(vec![Some(echo("B:"))]);
    assert_eq!(t.join().unwrap().unwrap(), "B:early");
}

#[test]
fn starting_gives_up_at_its_deadline_and_on_idle() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let a = f.addrs()[0];
    f.starting(Instant::now() + Duration::from_millis(100));
    let t0 = Instant::now();
    assert!(closed(a));
    assert!(t0.elapsed() >= Duration::from_millis(90));

    f.starting(Instant::now() + Duration::from_secs(10));
    let t = std::thread::spawn(move || closed(a));
    wait_until(|| f.stats().accepted == 2);
    f.idle();
    assert!(t.join().unwrap());
}

#[test]
fn a_gate_change_ends_every_proxied_session() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    f.live(vec![Some(echo("C:"))]);
    let mut c = TcpStream::connect(f.addrs()[0]).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.write_all(b"1").unwrap();
    let mut buf = [0u8; 16];
    assert_eq!(c.read(&mut buf).unwrap(), 3);
    assert_eq!(f.active(), 1);
    f.live(vec![Some(echo("D:"))]);
    // EOF or reset: either way no more data.
    assert!(!matches!(c.read(&mut buf), Ok(n) if n > 0));
    wait_until(|| f.active() == 0);
    assert_eq!(roundtrip(f.addrs()[0], "2").unwrap(), "D:2");
}

#[test]
fn an_unreachable_target_is_refused_and_eof_propagates() {
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    f.live(vec![Some(dead)]);
    assert!(closed(f.addrs()[0]));
    wait_until(|| f.stats().refused == 1);

    // Client half-close reaches the server, whose close reaches the client.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let up = l.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut all = String::new();
        s.read_to_string(&mut all).unwrap();
        s.write_all(format!("got {all}").as_bytes()).unwrap();
    });
    f.live(vec![Some(up)]);
    let mut c = TcpStream::connect(f.addrs()[0]).unwrap();
    c.write_all(b"abc").unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    let mut reply = String::new();
    c.read_to_string(&mut reply).unwrap();
    assert_eq!(reply, "got abc");
    server.join().unwrap();
}

#[test]
fn binding_a_taken_port_names_it_and_drop_stops_listening() {
    // A fixed port below the ephemeral range (32768+): once dropped, no other test's `bind(0)`
    // can take it before the connect below checks that nothing listens.
    let f = (19_000..19_500)
        .find_map(|p| Forwarder::bind(Ipv4Addr::LOCALHOST, &[p]).ok())
        .expect("a free port in 19000..19500");
    let port = f.addrs()[0].port();
    let e = Forwarder::bind(Ipv4Addr::LOCALHOST, &[port]).err().unwrap();
    assert!(e.to_string().contains(&format!("bind 127.0.0.1:{port}")), "{e}");
    let addr = f.addrs()[0];
    // Drop wakes the accept thread at once rather than at its next poll tick.
    let t = Instant::now();
    drop(f);
    assert!(t.elapsed() < Duration::from_millis(50), "{:?}", t.elapsed());
    // Nothing listens any more — once a child another test forks at that moment has exec'd
    // (closing its inherited copy of the listener: sockets are close-on-exec).
    wait_until(|| {
        TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
    });
}

/// A program that is being started has copies of all open ports until it runs. Such a copy is waited for, a
/// port that is somebody else's isn't.
#[test]
fn a_port_this_process_just_closed_is_waited_for_and_somebody_elses_is_not() {
    let theirs = |p| TcpListener::bind((Ipv4Addr::LOCALHOST, p));
    let ours = |ports: &[u16]| Forwarder::bind(Ipv4Addr::LOCALHOST, ports);
    let (port, second) = (18_000..18_400)
        .step_by(2)
        .find_map(|p| ours(&[p]).and_then(|_| theirs(p + 1)).ok().map(|l| (p, l)))
        .expect("two free ports in 18000..18400");
    // (Any of the tries, as the machine may be busy.)
    let at_once = (0..20).any(|_| {
        let t = Instant::now();
        let e = ours(&[port + 1]).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
        t.elapsed() < Duration::from_millis(10)
    });
    assert!(at_once);
    // Of two ports the second is taken: the first was open, and is closed again.
    for ports in [&[port][..], &[port, port + 1]] {
        let mut copy = None;
        wait_until(|| {
            drop(ours(ports));
            copy = theirs(port).ok();
            copy.is_some()
        });
        let closed = Instant::now();
        let program = std::thread::spawn(move || {
            std::thread::sleep(COPY_LIVES / 5);
            drop(copy);
        });
        let f = ours(&[port]);
        program.join().unwrap();
        // (A machine that slept through the wait proves nothing.)
        assert!(f.is_ok() || closed.elapsed() >= COPY_LIVES, "{f:?}");
    }
    drop(second);
}

/// Somebody's own server listens on every address: its local players must not end up here.
#[test]
fn a_port_somebody_serves_on_every_address_is_taken() {
    let (port, theirs) = (19_500..19_900)
        .find_map(|p| TcpListener::bind((Ipv4Addr::UNSPECIFIED, p)).ok().map(|l| (p, l)))
        .expect("a free port in 19500..19900");
    let e = Forwarder::bind(Ipv4Addr::LOCALHOST, &[port]).err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
    drop(theirs);
}

/// A gate change shuts the upstream too: a guest that never sends again must not pin the
/// session's threads (the client side closing only half-closes the upstream).
#[test]
fn a_gate_change_releases_a_silent_upstream() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let up = l.local_addr().unwrap();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // Accept and hold the connection open without ever writing or closing it.
        let (s, _) = l.accept().unwrap();
        held_tx.send(s).unwrap();
    });
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    f.live(vec![Some(up)]);
    let _c = TcpStream::connect(f.addrs()[0]).unwrap();
    let _server_end = held_rx.recv().unwrap();
    wait_until(|| f.active() == 1 && f.sessions() == 1);
    f.idle();
    wait_until(|| f.active() == 0 && f.sessions() == 0);
}

#[test]
fn sessions_beyond_the_cap_are_refused_at_once() {
    // Both ends of each are this process's, and a Mac's terminal gives 256 files.
    #[cfg(target_os = "macos")]
    propel_vmhost::more_files();
    let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    f.starting(Instant::now() + Duration::from_secs(30));
    let held: Vec<TcpStream> = (0..MAX_SESSIONS)
        .map(|_| TcpStream::connect(f.addrs()[0]).unwrap())
        .collect();
    wait_until(|| f.sessions() == MAX_SESSIONS);
    let t = Instant::now();
    assert!(closed(f.addrs()[0]), "over the cap: closed, not held");
    assert!(t.elapsed() < Duration::from_secs(5));
    wait_until(|| f.stats().refused == 1);
    assert_eq!(f.sessions(), MAX_SESSIONS);
    f.idle();
    wait_until(|| f.sessions() == 0);
    drop(held);
}

// ---- the game port: handshakes, players, zero-kick drains --------------------------------------

use super::testutil::*;
use crate::mc::handshake::wire::{handshake, login};

#[test]
fn the_game_port_tracks_players_until_they_leave() {
    let paper = FakePaper::start();
    let f = game(1);
    f.live(vec![Some(paper.addr)]);
    let a = join(&f, &paper, 777, "localhost", "Steve");
    let b = join(&f, &paper, 765, "mc.example.com\0FML3\0", "Alex");
    let players = f.players();
    assert_eq!(players.len(), 2);
    assert_eq!(
        players[0],
        ConnectedPlayer {
            name: "Steve".into(),
            host: "localhost".into(),
            port: f.addrs()[0].port(),
            protocol: 777,
        }
    );
    assert_eq!(
        players[0].transfer_command(crate::mc::handshake::TRANSFER_NAMESPACED),
        Some(format!(
            "minecraft:transfer localhost {} Steve",
            f.addrs()[0].port()
        ))
    );
    assert_eq!(players[1].host, "mc.example.com\0FML3\0");
    assert!(!players[1].transferable(), "1.20.4 has no transfer");
    // A client that leaves takes its record with it, even with the guest's half still open.
    drop(a);
    wait_until(|| f.players().len() == 1);
    assert_eq!(f.players()[0].name, "Alex");
    drop(b);
    wait_until(|| f.players().is_empty() && f.active() == 0);
}

#[test]
fn a_transfer_reaches_the_guest_as_a_login_unless_rewriting_is_off() {
    let paper = FakePaper::start();
    let f = game(1);
    f.live(vec![Some(paper.addr)]);
    let a = f.addrs()[0];
    let transfer = login(777, "localhost", a.port(), 3, "Steve");
    let mut c = connect_with(a, &transfer);
    let seen = paper.prefix();
    assert_eq!(seen, login(777, "localhost", a.port(), 2, "Steve"));
    expect_welcome(&mut c);
    let raw = Forwarder::bind_with(
        Ipv4Addr::LOCALHOST,
        &[0],
        Options {
            rewrite_transfer: false,
            ..Options::GAME
        },
    )
    .unwrap();
    raw.live(vec![Some(paper.addr)]);
    let transfer = login(777, "localhost", raw.addrs()[0].port(), 3, "Steve");
    let mut c2 = connect_with(raw.addrs()[0], &transfer);
    assert_eq!(paper.prefix(), transfer);
    expect_welcome(&mut c2);
}

#[test]
fn status_and_legacy_pings_and_extra_ports_pass_through_raw() {
    let paper = FakePaper::start();
    let f = game(2);
    f.live(vec![Some(paper.addr), Some(echo("X:"))]);
    let a = f.addrs()[0];
    let mut status = handshake(777, b"localhost", a.port(), 1);
    status.extend(crate::mc::handshake::wire::frame(0, &[]));
    let mut c = connect_with(a, &status);
    assert_eq!(paper.prefix(), status);
    expect_welcome(&mut c);
    assert!(f.players().is_empty(), "a ping is no player");
    // Extra ports never sniff: anything goes.
    assert_eq!(roundtrip(f.addrs()[1], "hello").unwrap(), "X:hello");
    // A legacy ping is passed to an echo port the same way.
    let f2 = game(1);
    f2.live(vec![Some(echo("L:"))]);
    let mut c = connect_with(f2.addrs()[0], &[0xFE, 0x01]);
    let mut buf = [0u8; 4];
    c.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"L:\xFE\x01");
}

#[test]
fn garbage_slow_and_idle_game_port_clients_are_refused() {
    let f = Forwarder::bind_with(
        Ipv4Addr::LOCALHOST,
        &[0],
        Options {
            sniff_timeout: Duration::from_millis(150),
            ..Options::GAME
        },
    )
    .unwrap();
    let a = f.addrs()[0];
    // Idle: closed at once, without waiting for a handshake.
    let t = Instant::now();
    let mut c = TcpStream::connect(a).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(eof(&mut c));
    assert!(t.elapsed() < Duration::from_millis(100), "{:?}", t.elapsed());
    f.live(vec![Some(echo("E:"))]);
    // Garbage (a zero packet length): refused at once (nothing reaches the guest).
    let t = Instant::now();
    let mut c = connect_with(a, &[0x00]);
    assert!(eof(&mut c));
    assert!(t.elapsed() < Duration::from_millis(100), "{:?}", t.elapsed());
    // Silent: dropped at the sniff deadline.
    let t = Instant::now();
    let mut c = TcpStream::connect(a).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(eof(&mut c));
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(140) && e < Duration::from_secs(2),
        "{e:?}"
    );
    wait_until(|| f.sessions() == 0 && f.stats().refused == 3 && f.stats().proxied == 0);
}

#[test]
fn a_drain_holds_reconnects_across_the_old_guests_teardown_into_the_new_one() {
    let paper_a = FakePaper::start();
    let paper_b = FakePaper::start();
    let f = game(2);
    let port = f.addrs()[0].port();
    f.live(vec![Some(paper_a.addr), Some(echo("X:"))]);
    let mut steve = join(&f, &paper_a, 777, "localhost", "Steve");
    let alex = join(&f, &paper_a, 777, "127.0.0.1", "Alex");
    let mut old = join(&f, &paper_a, 700, "localhost", "Oldie");
    let mut extra = connect_with(f.addrs()[1], b"x");
    let mut buf = [0u8; 3];
    extra.read_exact(&mut buf).unwrap();

    let t0 = Instant::now();
    f.draining(t0 + Duration::from_secs(10));
    assert!(matches!(f.gate(), Gate::Draining { .. }));
    // Only the transferable players stay; an old client and the extra port end now.
    assert!(eof(&mut old));
    assert!(eof(&mut extra));
    let names: Vec<String> = f.players().into_iter().map(|p| p.name).collect();
    assert_eq!(names, ["Steve", "Alex"]);
    let cmds: Vec<String> = f
        .players()
        .iter()
        .filter_map(|p| p.transfer_command(crate::mc::handshake::TRANSFER_NAMESPACED))
        .collect();
    assert_eq!(
        cmds,
        [
            format!("minecraft:transfer localhost {port} Steve"),
            format!("minecraft:transfer 127.0.0.1 {port} Alex"),
        ]
    );
    // The live sessions still carry traffic (the old guest's Transfer packet).
    steve.write_all(b"still").unwrap();

    // The players follow their transfer: they reconnect (held) and close the old session.
    let a = f.addrs()[0];
    let mut steve2 = connect_with(a, &login(777, "localhost", port, 3, "Steve"));
    let mut alex2 = connect_with(a, &login(777, "127.0.0.1", port, 3, "Alex"));
    drop(steve);
    drop(alex);
    let t = Instant::now();
    assert_eq!(f.wait_drained(Duration::from_secs(5)), 0);
    assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    assert!(f.players().is_empty());
    // The guest kept its half open, which it says a moment later.
    wait_until(|| !paper_a.half_open.lock().unwrap().is_empty());

    // Hand-off: the old guest's teardown releases the gate, which stays Starting.
    f.hand_off(t0 + Duration::from_secs(10));
    assert!(f.handed_off());
    f.release();
    assert!(matches!(f.gate(), Gate::Starting { .. }));
    // The new guest's restore takes the gate over (its own Starting); still held, and still
    // handed off until it goes live (a retried restore keeps them).
    f.starting(Instant::now() + Duration::from_secs(10));
    assert!(f.handed_off());
    std::thread::sleep(Duration::from_millis(50));
    wait_until(|| f.sessions() == 2);
    assert_eq!(f.active(), 0);
    assert!(
        paper_b.prefixes.try_recv().is_err(),
        "nothing reached a guest yet"
    );

    // Live on the new guest: both spliced in, as plain logins.
    f.live(vec![Some(paper_b.addr), Some(echo("Y:"))]);
    let mut got = vec![paper_b.prefix(), paper_b.prefix()];
    got.sort();
    let mut want = vec![
        login(777, "localhost", port, 2, "Steve"),
        login(777, "127.0.0.1", port, 2, "Alex"),
    ];
    want.sort();
    assert_eq!(got, want);
    expect_welcome(&mut steve2);
    expect_welcome(&mut alex2);
    assert_eq!(f.players().len(), 2);
    assert!(
        paper_a.prefixes.try_recv().is_err(),
        "no reconnect reached the old guest"
    );
}

#[test]
fn an_uncooperative_client_is_cut_at_the_drain_timeout_and_held_reconnects_stay() {
    let paper_a = FakePaper::start();
    let paper_b = FakePaper::start();
    let f = game(1);
    let port = f.addrs()[0].port();
    f.live(vec![Some(paper_a.addr)]);
    let mut stuck = join(&f, &paper_a, 777, "localhost", "Stuck");
    let until = Instant::now() + Duration::from_secs(10);
    f.draining(until);
    let mut back = connect_with(f.addrs()[0], &login(777, "localhost", port, 3, "Other"));
    wait_until(|| f.sessions() == 2);
    let t = Instant::now();
    assert_eq!(f.wait_drained(Duration::from_millis(150)), 1);
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(140) && e < Duration::from_secs(1),
        "{e:?}"
    );
    assert!(eof(&mut stuck), "cut");
    assert!(f.players().is_empty());
    f.hand_off(until);
    wait_until(|| f.sessions() == 1);
    f.live(vec![Some(paper_b.addr)]);
    assert_eq!(paper_b.prefix(), login(777, "localhost", port, 2, "Other"));
    expect_welcome(&mut back);
}

#[test]
fn idling_a_handed_off_gate_closes_its_held_reconnects() {
    let f = game(1);
    let port = f.addrs()[0].port();
    f.starting(Instant::now() + Duration::from_secs(30));
    let mut held = connect_with(f.addrs()[0], &login(777, "localhost", port, 3, "Steve"));
    wait_until(|| f.sessions() == 1);
    f.hand_off(Instant::now() + Duration::from_secs(30));
    f.release();
    assert!(f.handed_off() && matches!(f.gate(), Gate::Starting { .. }));
    // A failed restore: the reset idles the gate; nobody waits for the deadline.
    let t = Instant::now();
    assert!(f.cancel_hand_off());
    assert!(eof(&mut held));
    assert!(t.elapsed() < Duration::from_millis(500));
    assert!(!f.handed_off());
    assert!(!f.cancel_hand_off(), "nothing left to cancel");
    // The next instance's restore keeps the hand-off (a retried restore keeps what is held);
    // going live ends it, and a gate live again is its instance's: cancelling leaves it be.
    f.hand_off(Instant::now() + Duration::from_secs(30));
    f.starting(Instant::now() + Duration::from_secs(30));
    assert!(f.handed_off() && matches!(f.gate(), Gate::Starting { .. }));
    f.live(vec![None]);
    assert!(!f.handed_off() && !f.cancel_hand_off());
    assert!(matches!(f.gate(), Gate::Live { .. }));
    wait_until(|| f.sessions() == 0);
    // The old instance dying mid-drain leaves the gate to the reset, whose guard idles it.
    f.draining(Instant::now() + Duration::from_secs(30));
    f.release();
    assert!(f.handed_off() && matches!(f.gate(), Gate::Draining { .. }));
    assert!(f.cancel_hand_off());
    assert_eq!(f.gate(), Gate::Idle);
    // Without a hand-off, a release idles at once.
    f.starting(Instant::now() + Duration::from_secs(30));
    f.release();
    assert_eq!(f.gate(), Gate::Idle);
    // Draining without a single player drains at once; a drain also ends at its deadline.
    assert_eq!(f.wait_drained(Duration::from_secs(5)), 0);
    f.draining(Instant::now() + Duration::from_millis(100));
    let t = Instant::now();
    let mut c = connect_with(f.addrs()[0], &login(777, "localhost", port, 2, "Late"));
    assert!(eof(&mut c));
    assert!(t.elapsed() >= Duration::from_millis(80), "{:?}", t.elapsed());
}

/// `Login Start`'s name is unauthenticated: a client that never gets past `online-mode`
/// encryption must not be a player a reset sends `/transfer` for (to the host it named), nor
/// keep a session once the guest has dropped it.
#[test]
fn a_login_the_guest_never_accepted_is_no_player_and_ends_with_the_guests_half() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let up = l.local_addr().unwrap();
    let (drop_tx, drop_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        crate::mc::handshake::sniff(&mut s, Duration::from_secs(5)).unwrap();
        // An encryption request's worth, then the login times out.
        s.write_all(&[0x42; 300]).unwrap();
        let _ = drop_rx.recv();
    });
    let f = game(1);
    f.live(vec![Some(up)]);
    let port = f.addrs()[0].port();
    let mut c = connect_with(f.addrs()[0], &login(777, "evil.example", port, 2, "Victim"));
    let mut buf = [0u8; 300];
    c.read_exact(&mut buf).unwrap();
    wait_until(|| f.active() == 1);
    assert!(f.players().is_empty(), "not joined, no player");
    // The guest drops it; the client, silent, loses its session with it.
    drop(drop_tx);
    assert!(eof(&mut c));
    wait_until(|| f.active() == 0 && f.sessions() == 0);
}

#[test]
fn a_gate_handle_drives_the_forwarder_it_came_from() {
    let f = game(1);
    let h = f.handle();
    assert!(format!("{h:?}").contains("Idle"));
    h.live(vec![Some(echo("H:"))]);
    assert!(matches!(f.gate(), Gate::Live { .. }));
    h.idle();
    assert_eq!(f.gate(), Gate::Idle);
}

#[test]
fn the_first_join_is_remembered_until_the_next_instance_starts() {
    let paper = FakePaper::start();
    let f = game(1);
    let h = f.handle();
    f.live(vec![Some(paper.addr)]);
    assert_eq!(h.first_joined(), None);
    let before = Instant::now();
    let a = join(&f, &paper, 777, "localhost", "Steve");
    let first = h.first_joined().expect("the join is recorded");
    assert!(first >= before);
    let b = join(&f, &paper, 777, "localhost", "Alex");
    assert_eq!(h.first_joined(), Some(first), "the first one only");
    drop((a, b));
    // A new instance behind the gate starts from no join.
    f.starting(Instant::now() + Duration::from_secs(5));
    assert_eq!(h.first_joined(), None);
}

#[test]
fn ports_are_added_with_the_others_open_and_whom_the_gate_holds_kept() {
    let mut f = game(1);
    f.starting(Instant::now() + Duration::from_secs(30));
    let game_port = f.addrs()[0];
    let mut held = connect_with(game_port, &login(777, "localhost", game_port.port(), 2, "Steve"));
    wait_until(|| f.sessions() == 1);
    let more = Listener::open_all(Ipv4Addr::LOCALHOST, &[0]).unwrap();
    let extra = more[0].local_addr().unwrap();
    // Open already: who comes before it is accepted on waits.
    let mut early = connect_with(extra, b"x");
    f.add(more).unwrap();
    assert_eq!(f.addrs(), [game_port, extra]);
    assert_eq!(f.gate(), f.handle().gate());
    let paper = FakePaper::start();
    f.live(vec![Some(paper.addr), Some(echo("X:"))]);
    expect_welcome(&mut held);
    paper.prefix();
    let mut buf = [0u8; 3];
    early.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"X:x");
    // Both are accepted on from now on, and closed with it.
    let _alex = join(&f, &paper, 777, "localhost", "Alex");
    assert_eq!(roundtrip(extra, "y").unwrap(), "X:y");
    drop(f);
    wait_until(|| [game_port, extra].iter().all(|a| TcpStream::connect(a).is_err()));
}
