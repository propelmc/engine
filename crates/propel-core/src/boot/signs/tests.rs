use super::*;
use std::io::Write;
use std::net::TcpListener;

fn at(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn waiting_for(line: &str) -> Signs {
    Signs::new(Some(regex::Regex::new(line).unwrap()))
}

#[test]
fn the_done_line_is_enough_at_once() {
    let mut s = Signs::new(None);
    s.logged("[INFO]: Loading", at(1));
    assert_eq!((s.up(at(299)), s.done()), (None, None));
    s.logged(r#"[INFO]: Done (1.5s)! For help, type "help""#, at(3));
    s.logged("[INFO]: Done (9.9s)! again", at(4));
    assert_eq!((s.up(at(4)), s.done()), (Some(Sign::Done), Some((at(3), 1.5))));
    assert_eq!(Sign::Done.note(), None, "nothing to tell");
}

#[test]
fn a_server_without_that_line_is_up_once_it_answered_every_ping_for_a_while() {
    let mut s = Signs::new(None);
    s.logged("The realm is open", at(1));
    s.pinged(true, at(2));
    s.pinged(true, at(6));
    assert_eq!(
        s.up(at(60)),
        None,
        "how long the answers go back counts, not when it is asked"
    );
    s.pinged(false, at(6));
    s.pinged(true, at(7));
    s.pinged(true, at(11));
    assert_eq!(s.up(at(11)), None, "one without an answer starts it anew");
    s.pinged(true, at(12));
    assert_eq!(s.up(at(12)), Some(Sign::Answers));
    let note = Sign::Answers.note().unwrap();
    assert!(
        note.contains("no `Done (` line") && note.contains("pings for 5 s"),
        "{note}"
    );
}

#[test]
fn the_recipes_line_counts_once_nothing_is_logged_after_it() {
    let mut s = waiting_for("^My plugin is ready$");
    s.logged("Preparing the world", at(1));
    assert!(!s.is_line_there());
    assert_eq!(s.up(at(200)), None, "quiet, but the line isn't there");
    s.logged("My plugin is ready", at(200));
    assert!(s.is_line_there());
    // The server has only begun: with the line alone it would be saved in the middle of its start.
    s.logged("Preparing the world: 50 %", at(220));
    assert_eq!(s.up(at(249)), None);
    assert_eq!(s.up(at(250)), Some(Sign::Line));
    let note = Sign::Line.note().unwrap();
    assert!(note.contains("the line of `ready`"), "{note}");
}

#[test]
fn a_server_that_never_stops_logging_is_up_some_time_after_the_recipes_line() {
    let mut s = waiting_for("open");
    s.logged("The realm is open", at(10));
    for t in 11..=130 {
        assert_eq!(s.up(at(t - 1)), None);
        s.logged("tick", at(t));
    }
    assert_eq!(s.up(at(130)), Some(Sign::Line));
}

#[test]
fn what_was_missing_is_named() {
    let mut s = Signs::new(None);
    let what = s.missing();
    assert!(
        what.contains("no `Done (` line") && what.contains(r#"ready = "log:"#),
        "{what}"
    );
    s.logged("Done (1.0s)!", at(1));
    assert_eq!(s.missing(), "no SLP answer on the direct address");
    let mut s = waiting_for("open");
    s.logged("Done (1.0s)!", at(1));
    assert_eq!(s.missing(), r#"no log line matching "open""#);
    let mut s = waiting_for("open");
    s.logged("open", at(1));
    assert_eq!(
        s.missing(),
        "no `Done (` line and no steady answer to status pings"
    );
}

/// Status pings beside the wait: what they hear, and that they end with their [`Asker`].
#[test]
fn an_asker_hears_whether_the_server_answers_until_it_is_dropped() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = Asker::start(l.local_addr().unwrap());
    let heard = |a: &Asker| {
        loop {
            if let Some((_, h)) = a.heard().pop() {
                return h;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // A server that isn't up yet closes the connection.
    drop(l.accept().unwrap());
    assert!(heard(&a).is_none());

    let (mut s, _) = l.accept().unwrap();
    let status = br#"{"version":{"name":"Fake 1","protocol":776}}"#;
    let mut body = Vec::new();
    slp::write_varint(&mut body, status.len() as i32);
    body.extend_from_slice(status);
    s.write_all(&slp::frame(0, &body)).unwrap();
    // Its handshake, its request, then the ping, whose token comes back.
    let mut r = std::io::BufReader::new(s.try_clone().unwrap());
    let token = loop {
        if let (1, token) = slp::read_packet(&mut r).unwrap() {
            break token;
        }
    };
    s.write_all(&slp::frame(1, &token)).unwrap();
    assert_eq!(heard(&a).unwrap().protocol, 776);

    let theirs = Arc::downgrade(&a.heard);
    drop(a);
    while theirs.strong_count() > 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
}
