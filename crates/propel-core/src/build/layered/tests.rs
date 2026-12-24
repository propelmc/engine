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
        no_room.detail("snp_1", &["A".into()]),
        "A didn't load into a running server: 3 MiB are free"
    );
    assert!(matches!(Failure::not_loaded(unsupported(false)).of, Of::Server));
}
