use super::*;
use crate::mc::handshake::TRANSFER_NAMESPACED as NS;
use crate::mc::handshake::wire::login;
use crate::net::forward::testutil::*;
use crate::net::forward::{Forwarder, Gate};
use std::io::Write;
use std::net::TcpStream;
use std::sync::Mutex;

const T: Duration = Duration::from_millis(150);
/// For a drain that has nobody to wait for, and so never gets there.
const LONG: Duration = Duration::from_secs(60);

fn live_game() -> (Forwarder, FakePaper) {
    let paper = FakePaper::start();
    let f = game(2);
    f.live(vec![Some(paper.addr)]);
    (f, paper)
}

fn hold() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

fn cut(players: u32, why: &str) -> Option<CutOff> {
    let why = why.to_owned();
    Some(CutOff { players, why })
}

#[test]
fn no_transferable_player_takes_the_fast_path() {
    let (f, paper) = live_game();
    let mut sent = false;
    let mut send = |_: &[String]| {
        sent = true;
        1
    };
    // Nothing waits for the drain timeout; the gate is untouched.
    let t = Instant::now();
    assert!(
        drain(&f.handle(), Some(NS), &mut send, LONG, hold())
            .handoff
            .is_none()
    );
    assert!(t.elapsed() < LONG, "{:?}", t.elapsed());
    // A pre-1.20.5 client is no reason to drain either.
    let _old = join(&f, &paper, 765, "localhost", "Oldie");
    let d = drain(&f.handle(), Some(NS), &mut send, T, hold());
    assert!(d.handoff.is_none());
    let older = "their Minecraft is older than 1.20.5, or their name or the address they used can't be sent";
    assert_eq!(d.cuts.said(), cut(1, older));
    // Nor is anyone on a server that has no such command.
    let _new = join(&f, &paper, 777, "localhost", "Newbie");
    let d = drain(&f.handle(), None, &mut send, T, hold());
    assert!(d.handoff.is_none());
    assert_eq!(
        d.cuts.said(),
        cut(2, "this server software has no `transfer` command")
    );
    assert!(!sent);
    assert!(matches!(f.gate(), Gate::Live { .. }), "untouched");
}

#[test]
fn players_are_transferred_held_and_released_to_the_next_instance() {
    let (f, paper) = live_game();
    let port = f.addrs()[0].port();
    let steve = join(&f, &paper, 777, "localhost", "Steve");
    let alex = join(&f, &paper, 777, "mc.example.com.", "Alex");
    let clients = Mutex::new(vec![steve, alex]);
    let mut lines = Vec::new();
    let h = drain(
        &f.handle(),
        Some(NS),
        |l| {
            // The gate drains before any line goes out.
            assert!(matches!(f.gate(), Gate::Draining { .. }));
            lines = l.to_vec();
            // The clients follow their transfer: reconnect, then close the old session.
            for (name, host) in [("Steve", "localhost"), ("Alex", "mc.example.com.")] {
                let mut c = TcpStream::connect(f.addrs()[0]).unwrap();
                c.write_all(&login(777, host, port, 3, name)).unwrap();
                std::mem::forget(c);
            }
            clients.lock().unwrap().clear();
            l.len()
        },
        Duration::from_secs(5),
        hold(),
    );
    assert_eq!(h.cuts.said(), None);
    let h = h.handoff.expect("players to transfer");
    assert_eq!(
        lines,
        [
            format!("minecraft:transfer localhost {port} Steve"),
            format!("minecraft:transfer mc.example.com {port} Alex"),
        ]
    );
    assert_eq!(h.drained.transferred, 2);
    assert!(h.drained.drain_ms < 1000.0, "{}", h.drained.drain_ms);
    assert!(f.handed_off() && matches!(f.gate(), Gate::Starting { .. }));
    // The old instance's teardown leaves them held.
    f.release();
    wait_until(|| f.sessions() == 2);
    // The new instance goes live; the reset is done.
    let next = FakePaper::start();
    f.live(vec![Some(next.addr)]);
    let mut got = vec![next.prefix(), next.prefix()];
    got.sort();
    let mut want = vec![
        login(777, "localhost", port, 2, "Steve"),
        login(777, "mc.example.com.", port, 2, "Alex"),
    ];
    want.sort();
    assert_eq!(got, want, "spliced in as plain logins");
    let d = h.done();
    assert_eq!(d.transferred, 2);
    assert!(matches!(f.gate(), Gate::Live { .. }), "done never idles");
    // Players again once the new guest has let them in.
    wait_until(|| f.players().len() == 2);
}

#[test]
fn a_failed_reset_idles_the_gate_and_an_ignored_transfer_is_cut() {
    let (f, paper) = live_game();
    let port = f.addrs()[0].port();
    let mut stuck = join(&f, &paper, 777, "localhost", "Stuck");
    let t = Instant::now();
    let Drain { handoff, cuts, .. } = drain(&f.handle(), Some(NS), |l| l.len(), T, hold());
    let h = handoff.unwrap();
    assert!(t.elapsed() >= T);
    let why = "they were still there 150 ms after `minecraft:transfer`, which this server may not know";
    assert_eq!(cuts.said(), cut(1, why));
    assert_eq!(h.drained.transferred, 0, "nobody left for it");
    assert!(h.drained.drain_ms >= 140.0);
    assert!(eof(&mut stuck));
    let mut held = connect_with(f.addrs()[0], &login(777, "localhost", port, 3, "Stuck"));
    wait_until(|| f.sessions() == 1);
    // The restore failed: dropping the hand-off closes the held client at once.
    let t = Instant::now();
    drop(h);
    assert!(eof(&mut held));
    assert!(t.elapsed() < Duration::from_millis(500));
    assert_eq!(f.gate(), Gate::Idle);
    assert!(!f.handed_off());
}

#[test]
fn hold_keeps_new_connections_for_the_next_instance_or_idles_them() {
    let (f, _paper) = live_game();
    let port = f.addrs()[0].port();
    // Nobody drained, new connections held: the old instance's teardown leaves them be.
    let h = super::hold(&f.handle(), Instant::now() + Duration::from_secs(10));
    assert_eq!(
        h.drained,
        Drained {
            transferred: 0,
            drain_ms: 0.0
        }
    );
    assert!(f.handed_off() && matches!(f.gate(), Gate::Starting { .. }));
    let _c = connect_with(f.addrs()[0], &login(777, "localhost", port, 2, "Early"));
    wait_until(|| f.sessions() == 1);
    f.release();
    assert!(
        matches!(f.gate(), Gate::Starting { .. }),
        "kept for the successor"
    );
    // Its successor takes it live, spliced in; `done` leaves it be.
    let next = FakePaper::start();
    f.live(vec![Some(next.addr)]);
    assert_eq!(next.prefix(), login(777, "localhost", port, 2, "Early"));
    h.done();
    assert!(matches!(f.gate(), Gate::Live { .. }));

    // Nobody took it over (the capture failed): dropped, it idles and closes what it held.
    let (f, _paper) = live_game();
    let port = f.addrs()[0].port();
    let h = super::hold(&f.handle(), Instant::now() + Duration::from_secs(10));
    let mut c = connect_with(f.addrs()[0], &login(777, "localhost", port, 2, "Late"));
    wait_until(|| f.sessions() == 1);
    drop(h);
    assert!(eof(&mut c));
    assert_eq!(f.gate(), Gate::Idle);
    assert!(!f.handed_off());
}

#[test]
fn a_hold_refused_before_the_pause_goes_live_again() {
    let (f, paper) = live_game();
    let h = super::hold(&f.handle(), Instant::now() + Duration::from_secs(10));
    // The checkpoint's instance hands its VM back: `live` ends the hand-off, the drop is a no-op.
    f.live(vec![Some(paper.addr)]);
    drop(h);
    assert!(matches!(f.gate(), Gate::Live { .. }) && !f.handed_off());
}

#[test]
fn a_drain_whose_lines_all_failed_is_a_plain_reset() {
    let (f, paper) = live_game();
    let mut steve = join(&f, &paper, 777, "localhost", "Steve");
    let t = Instant::now();
    let d = drain(&f.handle(), Some(NS), |_| 0, LONG, hold());
    assert!(d.handoff.is_none());
    assert_eq!(
        d.cuts.said(),
        cut(1, "the server's console didn't take `minecraft:transfer`")
    );
    assert!(t.elapsed() < LONG, "nobody to wait for: {:?}", t.elapsed());
    assert!(eof(&mut steve));
    assert_eq!(f.gate(), Gate::Idle);
    assert!(!f.handed_off());
}

#[test]
fn a_name_two_sessions_claim_is_never_sent() {
    let (f, paper) = live_game();
    let port = f.addrs()[0].port();
    let _a = join(&f, &paper, 777, "localhost", "Steve");
    let _b = join(&f, &paper, 777, "evil.example", "Steve");
    // The same player to the server, which matches names ignoring case.
    let _c = join(&f, &paper, 777, "evil.example", "sTEVE");
    let _alex = join(&f, &paper, 777, "localhost", "Alex");
    let mut lines = Vec::new();
    let d = drain(
        &f.handle(),
        Some(NS),
        |l| {
            lines = l.to_vec();
            l.len()
        },
        T,
        hold(),
    );
    assert_eq!(lines, [format!("minecraft:transfer localhost {port} Alex")]);
    assert_eq!(d.handoff.unwrap().drained.transferred, 0);
    let twice = "their name is on two connections, so nobody can say whose it is";
    let stayed = "they were still there 150 ms after `minecraft:transfer`, which this server may not know";
    assert_eq!(d.cuts.said(), cut(4, &format!("3: {twice}; 1: {stayed}")));
    // Nothing but duplicates: nothing sent, a plain reset.
    let (f, paper) = live_game();
    let _a = join(&f, &paper, 777, "localhost", "Steve");
    let _b = join(&f, &paper, 777, "evil.example", "Steve");
    let mut called = false;
    let send = |_: &[String]| {
        called = true;
        1
    };
    let d = drain(&f.handle(), Some(NS), send, T, hold());
    assert!(d.handoff.is_none());
    assert_eq!(d.cuts.said(), cut(2, twice));
    assert!(!called);
    assert_eq!(f.gate(), Gate::Idle);
}

#[test]
fn only_a_minecraft_server_transfers_its_players() {
    use crate::recipe::ServerType;
    for k in [ServerType::Paper, ServerType::Folia, ServerType::Purpur] {
        assert_eq!(super::transfer_verb(&k), Some(NS), "{k}");
    }
    // A vanilla dispatcher has no namespaced aliases.
    for k in [ServerType::Fabric, ServerType::Vanilla] {
        assert_eq!(super::transfer_verb(&k), Some("transfer"), "{k}");
    }
    assert_eq!(super::transfer_verb(&ServerType::Velocity), None);
}

#[test]
fn whom_the_next_server_doesnt_let_in_is_asked_for_once_per_version() {
    let asked = Mutex::new(Vec::new());
    let own = |p: i32| {
        asked.lock().unwrap().push(p);
        Some(777)
    };
    // Its own version, twice, and two others: three players it turns away.
    assert_eq!(strangers(&[776, 777, 776, 775, 777], own), 3);
    asked.lock().unwrap().sort_unstable();
    assert_eq!(*asked.lock().unwrap(), [775, 776, 777]);
    // A proxy, or a server with a plugin for other versions, offers each its own.
    assert_eq!(strangers(&[776, 777], |p| Some(i64::from(p))), 0);
    // Nobody is said to be cut off by a guess.
    assert_eq!(strangers(&[776, 777], |_| None), 0);
    assert_eq!(strangers(&[776, 777], |_| Some(-1)), 0);
    assert_eq!(strangers(&[], |_| Some(777)), 0);
}

#[test]
fn a_drain_says_which_versions_it_sent() {
    let (f, paper) = live_game();
    let _players = [
        join(&f, &paper, 777, "localhost", "Steve"),
        join(&f, &paper, 776, "localhost", "Alex"),
        join(&f, &paper, 765, "localhost", "Oldie"),
    ];
    let mut d = drain(&f.handle(), Some(NS), <[String]>::len, T, hold());
    d.sent.sort_unstable();
    assert_eq!(d.sent, [776, 777]);
    // Whom the next server turns away counts beside those that couldn't be sent.
    let server = crate::manifest::tests::sample().guest.server;
    let before = d.cuts.said().unwrap().players;
    d.cuts.add(1, another_version(&server));
    let c = d.cuts.said().unwrap();
    assert_eq!(c.players, before + 1);
    let its = format!("({} {})", server.kind.as_str(), server.version);
    assert!(c.why.contains(&its), "{}", c.why);
}
