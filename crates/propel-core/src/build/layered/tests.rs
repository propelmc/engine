use super::*;

#[test]
fn a_line_says_that_somebody_lacks_the_network_that_a_bake_has() {
    for (line, is_so) in [
        ("java.net.UnknownHostException: news.example", true),
        (
            "Caused by: java.net.ConnectException: Network is unreachable",
            true,
        ),
        (
            "java.net.http.HttpConnectTimeoutException: HTTP connect timed out",
            true,
        ),
        (
            "java.net.SocketTimeoutException: connect to 10.0.0.127:3306",
            true,
        ),
        ("Temporary failure in name resolution", true),
        ("java.net.UnknownHostException: fill.papermc.io", false),
        // A bake has no more of a database on its own machine, or of a service that says no.
        ("java.net.ConnectException: Connection refused", false),
        (
            "connect timed out: localhost/127.0.0.1:5432, SocketTimeoutException",
            false,
        ),
        ("io.netty.channel.ConnectTimeoutException: /[::1]:6379", false),
        ("java.net.SocketTimeoutException: /[0:0:0:0:0:0:0:1]:6379", false),
        ("java.net.SocketTimeoutException: /[2001:db8::1]:6379", true),
        ("[Shop] Connected", false),
    ] {
        assert_eq!(misses_network(line), is_so, "{line}");
    }
}

/// What a plugin puts off until two seconds later is done in the snapshot, or is in the log.
#[test]
fn a_late_plugin_runs_for_a_while_before_the_server_is_looked_at() {
    assert_eq!(crate::recipe::SETTLE_UNVISITED.as_secs(), 3);
    let loaded = |log_offset, ago: Duration| Loaded {
        layering: Layering::default(),
        log_offset,
        enabled: Instant::now().checked_sub(ago).unwrap(),
        has_lacked: false,
        in_vain: BTreeSet::new(),
        endless: BTreeSet::new(),
    };
    let just = loaded(Some(0), Duration::ZERO);
    let left = just.has_to_run_for();
    assert!(left > RUNS_FOR / 2 && left <= RUNS_FOR, "{left:?}");
    // The collection of its garbage is within that time.
    let before = just.has_to_settle_for();
    assert!(before <= RUNS_FOR - FOR_PREP && !before.is_zero(), "{before:?}");
    let old = loaded(Some(0), RUNS_FOR - FOR_PREP);
    assert!(old.has_to_settle_for().is_zero() && old.has_to_run_for() <= FOR_PREP);
    for l in [loaded(Some(0), RUNS_FOR), loaded(None, Duration::ZERO)] {
        assert_eq!(l.has_to_run_for(), Duration::ZERO);
    }
}

/// A server may lack memory while it gets the plugins, and get through it. What one of them does wrong later is its own.
#[test]
fn a_lack_of_memory_that_was_over_excuses_no_plugin() {
    let d = tempfile::tempdir().unwrap();
    let console = |said: &str| {
        let log = d.path().join(crate::fc::config::SERIAL_LOG);
        std::fs::write(log, format!("propel-guest-init: {said}\r\n")).unwrap();
        boot::has_lacked(d.path())
    };
    let short = || console("the server is short of memory");
    assert!(!console("the JVM exited with 7") && short());
    let explained = |e| boot::explained(e, d.path());
    let late = Of::Late(Fault::Failed, None);
    let off = || explained(PropelError::Internal("A was off".into()));
    assert!(late.is_for_memory(&off(), false), "in that very step");
    assert!(!late.is_for_memory(&off(), true));
    let halted = explained(PropelError::BootFailed {
        message: "the server exited with 7".into(),
        log_tail: vec![],
    });
    assert!(!late.is_for_memory(&halted, true), "{halted}");
    // It may lack it still, and nobody is held to account for the host's.
    let slow = explained(PropelError::timeout("the visit", Duration::ZERO));
    assert!(late.is_for_memory(&slow, true), "{slow}");
    assert!(Of::Host.is_for_memory(&off(), true));
    // It ended for it.
    console("the server ran out of memory: it has 1024 MiB");
    assert!(late.is_for_memory(&off(), true));
    // It never did.
    console("the JVM exited with 7");
    assert!(!late.is_for_memory(&off(), false));
}

/// The next version may be smaller, and that is all that was wrong.
#[test]
fn what_has_no_room_is_held_against_that_version() {
    let unsupported = |theirs| late_plugins::LoadError {
        error: PropelError::EnvUnsupported {
            message: "3 MiB are free".into(),
            remedy: None,
        },
        changed: false,
        theirs,
        is_lost: false,
        plugin: None,
    };
    let no_room = Failure::not_loaded(unsupported(true));
    assert!(matches!(no_room.of, Of::Late(Fault::Failed, None)));
    assert_eq!(
        no_room.detail(&["A".into()]),
        "A didn't load into a running server: 3 MiB are free"
    );
    assert!(matches!(Failure::not_loaded(unsupported(false)).of, Of::Server));
}

/// Whoever uses Propel through another tool has never heard of a base.
#[test]
fn what_failed_is_told_without_a_base() {
    let boom = || PropelError::Internal("boom".into());
    let (none, late) = (vec![], vec!["A".to_owned(), "B".to_owned()]);
    for (failure, late, says) in [
        (
            Failure::base(boom()),
            &late,
            "the snapshot without A, B can't be used",
        ),
        (
            Failure::base(boom()),
            &none,
            "the snapshot with all plugins can't be used",
        ),
        (
            Failure::snapshot(boom()),
            &late,
            "no snapshot could be made of a server that got A, B while it ran",
        ),
        (
            Failure::snapshot(boom()),
            &none,
            "no snapshot could be made of a server that was restored from one",
        ),
    ] {
        assert_eq!(failure.detail(late), format!("{says}: boom"));
    }
}
