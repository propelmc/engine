use super::*;
use propel_proto::ErrorCode;
use serde_json::Value;
use std::io::Cursor;
use std::net::TcpListener;

fn unchunk(wire: &str) -> std::io::Result<String> {
    let mut c = Chunked {
        inner: BufReader::new(Cursor::new(wire.as_bytes().to_vec())),
        left: 0,
        done: false,
    };
    let mut s = String::new();
    c.read_to_string(&mut s)?;
    // Past the end, it stays ended.
    assert_eq!(c.read(&mut [0u8; 4])?, 0);
    Ok(s)
}

#[test]
fn chunked_bodies_decode() {
    assert_eq!(
        unchunk("5\r\nhello\r\n1;ext=1\r\n \r\n5\r\nworld\r\n0\r\n\r\n").unwrap(),
        "hello world"
    );
    assert_eq!(unchunk("0\r\n\r\n").unwrap(), "");
    assert_eq!(
        unchunk("zz\r\n").unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(
        unchunk("9\r\nshort").unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn segments_are_percent_encoded() {
    assert_eq!(seg("ins_01ABC-x.y~z"), "ins_01ABC-x.y~z");
    assert_eq!(seg("a b/c?d#é"), "a%20b%2Fc%3Fd%23%C3%A9");
}

#[test]
fn targets_come_from_host_or_the_run_dir() {
    let d = tempfile::tempdir().unwrap();
    let mut ctx = Ctx::for_tests(d.path());
    let c = Client::new(&ctx, None);
    let sock = d.path().join("run").join("propel.sock");
    assert_eq!(c.target, Target::Unix(sock.clone()));
    assert_eq!(c.target.to_string(), format!("unix:{}", sock.display()));
    assert!(c.autostart.is_none(), "tests never start a daemon");
    ctx.autostart = true;
    let session = Client::new(&ctx, None).autostart.unwrap();
    assert_eq!((session.exe, session.store), (ctx.exe.clone(), ctx.store()));
    let c = Client::new(&ctx, Some(&Host::Unix("/x.sock".into())));
    assert_eq!((c.target, c.autostart), (Target::Unix("/x.sock".into()), None));
    let c = Client::new(&ctx, Some(&Host::Http("127.0.0.1:7171".into())));
    assert_eq!(c.target.to_string(), "http://127.0.0.1:7171");
}

#[test]
fn the_token_is_the_env_then_propel_home_then_the_users_mirror() {
    let d = tempfile::tempdir().unwrap();
    let mut ctx = Ctx::for_tests(d.path());
    let tcp = |ctx: &Ctx| match Client::new(ctx, Some(&Host::Http("h:1".into()))).target {
        Target::Tcp { token, .. } => token,
        Target::Unix(_) => unreachable!(),
    };
    // ~/.propel/api-token may exist on a developer's machine: only assert what this dir decides.
    std::fs::create_dir_all(&ctx.propel_home).unwrap();
    std::fs::write(ctx.propel_home.join("api-token"), "  from-home \n").unwrap();
    assert_eq!(tcp(&ctx).as_deref(), Some("from-home"));
    ctx.api_token = Some("from-env".into());
    assert_eq!(tcp(&ctx).as_deref(), Some("from-env"));
    ctx.api_token = Some(String::new());
    assert_eq!(
        tcp(&ctx).as_deref(),
        Some("from-home"),
        "an empty env token is no token"
    );
    std::fs::write(ctx.propel_home.join("api-token"), "\n").unwrap();
    let t = tcp(&ctx);
    assert_ne!(t.as_deref(), Some(""), "an empty file is no token");
}

#[test]
fn unreachable_daemons_name_the_fix() {
    let c = Client::with(Target::Unix("/run/propel/propel.sock".into()), None);
    let e = |k: std::io::ErrorKind| c.unreachable(&std::io::Error::from(k)).to_string();
    let denied = e(std::io::ErrorKind::PermissionDenied);
    assert_eq!(
        denied.contains("sudo usermod -aG propel $USER"),
        !cfg!(target_os = "macos"),
        "{denied}"
    );
    for (kind, linux) in [
        (std::io::ErrorKind::NotFound, "sudo systemctl start propel.socket"),
        (std::io::ErrorKind::ConnectionRefused, "sudo propel-engine setup"),
    ] {
        let fix = if cfg!(target_os = "macos") {
            "(`propel-engine setup` sets one up on this Mac)"
        } else {
            linux
        };
        assert!(e(kind).contains(fix), "{}", e(kind));
    }
    assert!(!e(std::io::ErrorKind::Other).contains("systemctl"));
    let t = Client::with(
        Target::Tcp {
            addr: "h:1".into(),
            token: None,
        },
        None,
    );
    let m = t.unreachable(&std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
    assert_eq!(m.code(), ErrorCode::DaemonUnreachable);
    assert!(m.to_string().contains("--http"), "{m}");
    // Through a bridge (WSL2's 127.0.0.1:7171, Lima's socket): the VM's daemon, nothing to
    // start or join on this host.
    for b in [t.bridged(), c.clone().bridged()] {
        let m = b
            .unreachable(&std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
            .to_string();
        assert!(
            m.contains("propel-engine vm status") && m.contains("propel-engine vm shell"),
            "{m}"
        );
        assert!(!m.contains("--http") && !m.contains("sudo"), "{m}");
    }
}

/// A TCP server answering every connection with `answer`.
fn server(answer: &'static str) -> Client {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            while r.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                line.clear();
            }
            let _ = s.write_all(answer.as_bytes());
        }
    });
    Client::with(Target::Tcp { addr, token: None }, None)
}

#[test]
fn answers_that_arent_a_propel_daemons_are_refused() {
    let c = server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
    let e = c.get::<Value>("/v1/health").unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(e.to_string().contains("isn't from a Propel daemon"), "{e}");
    let c = server("SSH-2.0-OpenSSH\r\n");
    assert_eq!(c.get::<Value>("/").unwrap_err().code(), ErrorCode::Internal);
}

#[test]
fn error_bodies_and_odd_statuses_become_errors() {
    let c = server("HTTP/1.1 502 Bad Gateway\r\nPropel-Api: 1\r\nContent-Length: 4\r\n\r\noops");
    let e = c.get::<Value>("/").unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(e.to_string().contains("the daemon answered 502: oops"), "{e}");
    assert_eq!(
        c.has_blob(&"0".repeat(64)).unwrap_err().code(),
        ErrorCode::Internal
    );
    let c = server("HTTP/1.1 200 OK\r\nPropel-Api: 1\r\nContent-Length: 3\r\n\r\n{x}");
    assert!(
        c.get::<Value>("/")
            .unwrap_err()
            .to_string()
            .contains("the daemon's answer")
    );
    // No length, no chunking: the body runs to the close.
    let c = server("HTTP/1.1 200 OK\r\nPropel-Api: 1\r\n\r\n{\"a\":1}");
    assert_eq!(c.get::<Value>("/").unwrap(), serde_json::json!({"a": 1}));
}

/// The client that starts `exe` as the session daemon of a store all of whose files are in `dir`, the
/// socket `sock` too.
#[cfg(unix)]
fn starting(exe: PathBuf, dir: &Path, sock: PathBuf) -> Client {
    crate::testkit::set_up(dir);
    let store = propel_core::store::Store::new(dir, propel_core::fsx::parent_dir(&sock));
    Client::with(Target::Unix(sock), Some(Session { exe, store }))
}

#[cfg(unix)]
#[test]
fn a_session_daemon_that_dies_at_once_says_why() {
    let d = tempfile::tempdir().unwrap();
    let exe = d.path().join("propel");
    crate::testkit::write_exe(
        &exe,
        "#!/bin/sh\necho \"$PROPEL_HOME $PROPEL_RUN_DIR $(pwd) $*\" >&2\necho 'error: no luck' >&2\nexit 3\n",
    );
    let sock = d.path().join("run/propel.sock");
    let c = starting(exe, d.path(), sock.clone());
    let e = c.get::<Value>("/v1/health").unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    let log = d.path().join("run/propel-serve.log");
    let why = format!("before it listened: error: no luck (its log: {})", log.display());
    assert!(e.to_string().ends_with(&why), "{e}");
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        text,
        format!(
            "{home} {home}/run / serve --session --idle-exit {SESSION_IDLE_EXIT}{} --listen unix:{}\n\
             error: no luck\n",
            SESSION_ARGS.iter().map(|a| format!(" {a}")).collect::<String>(),
            sock.display(),
            home = d.path().display(),
        ),
        "of the same places, and holding on to no directory of the command's"
    );
    // The next one's log doesn't take what this one said last with it.
    c.get::<Value>("/v1/health").unwrap_err();
    assert_eq!(
        std::fs::read_to_string(d.path().join("run/propel-serve.log.1")).unwrap(),
        text
    );
    // A binary that can't run at all.
    let c = starting(d.path().join("missing"), d.path(), sock);
    assert!(
        c.get::<Value>("/")
            .unwrap_err()
            .to_string()
            .contains("starting `")
    );
}

#[cfg(unix)]
#[test]
fn a_daemons_last_words_are_its_error_else_its_last_line() {
    let d = tempfile::tempdir().unwrap();
    let log = d.path().join("log");
    let at = format!("(its log: {})", log.display());
    for (text, want) in [
        (
            "one\nerror: a\nerror: b\n  hint: c\n\n",
            format!("error: b; hint: c {at}"),
        ),
        ("one\ntwo\n", format!("two {at}")),
        ("", format!("see {}", log.display())),
    ] {
        std::fs::write(&log, text).unwrap();
        assert_eq!(last_error(&log), want);
    }
    std::fs::remove_file(&log).unwrap();
    assert_eq!(last_error(&log), format!("see {}", log.display()));
}

#[cfg(unix)]
#[test]
fn a_session_daemon_is_used_once_it_listens() {
    // The stand-in binds the socket the client asked for and answers like a daemon. It runs in
    // its own session, so nothing ends it with the test: the alarm does when no request comes
    // (the client gave up, or a sandbox refuses its connections).
    let d = tempfile::tempdir().unwrap();
    let exe = d.path().join("propel");
    crate::testkit::write_exe(
        &exe,
        "#!/usr/bin/env python3\n\
         import signal, socket, sys\n\
         signal.alarm(60)\n\
         path = sys.argv[-1][len('unix:'):]\n\
         s = socket.socket(socket.AF_UNIX); s.bind(path); s.listen(4)\n\
         while True:\n\
         \x20   c, _ = s.accept()\n\
         \x20   if not c.recv(65536):\n\
         \x20       c.close(); continue\n\
         \x20   c.sendall(b'HTTP/1.1 200 OK\\r\\nPropel-Api: 1\\r\\nContent-Length: 11\\r\\n\\r\\n{\"up\":true}')\n\
         \x20   c.close(); break\n",
    );
    let c = starting(exe, d.path(), d.path().join("propel.sock"));
    assert_eq!(
        c.get::<Value>("/v1/health").unwrap(),
        serde_json::json!({"up": true})
    );
}

/// Several commands that find no daemon start one between them, once the daemon before it has let go
/// of the run directory.
#[cfg(unix)]
#[test]
fn commands_that_start_a_session_daemon_at_once_share_it() {
    let d = tempfile::tempdir().unwrap();
    let exe = d.path().join("propel");
    crate::testkit::write_exe(
        &exe,
        "#!/usr/bin/env python3\n\
         import os, signal, socket, sys\n\
         signal.alarm(20)\n\
         path = sys.argv[-1][len('unix:'):]\n\
         open(os.path.dirname(path) + '/started', 'a').write('x')\n\
         s = socket.socket(socket.AF_UNIX); s.bind(path); s.listen(64)\n\
         while True:\n\
         \x20   c, _ = s.accept()\n\
         \x20   if c.recv(65536):\n\
         \x20       c.sendall(b'HTTP/1.1 200 OK\\r\\nPropel-Api: 1\\r\\nContent-Length: 11\\r\\n\\r\\n{\"up\":true}')\n\
         \x20   c.close()\n",
    );
    let c = starting(exe, d.path(), d.path().join("propel.sock"));
    let store = c.autostart.as_ref().unwrap().store.clone();
    let ending = store.claim(Duration::ZERO).unwrap();
    std::thread::scope(|s| {
        let asked: Vec<_> = (0..6)
            .map(|_| s.spawn(|| c.get::<Value>("/v1/health").unwrap()))
            .collect();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!d.path().join("started").exists(), "not while the last one ends");
        drop(ending);
        for a in asked {
            assert_eq!(a.join().unwrap(), serde_json::json!({"up": true}));
        }
    });
    assert_eq!(std::fs::read_to_string(d.path().join("started")).unwrap(), "x");
}

/// A daemon that has the same directories but listens elsewhere isn't ending: there is no use in waiting.
#[cfg(unix)]
#[test]
fn a_command_starts_no_daemon_beside_one_that_listens_elsewhere() {
    let d = tempfile::tempdir().unwrap();
    let c = starting(d.path().join("never run"), d.path(), d.path().join("propel.sock"));
    let store = &c.autostart.as_ref().unwrap().store;
    let mut held = store.claim(Duration::ZERO).unwrap();
    let other = d.path().join("other.sock");
    held.sign(&propel_core::store::Daemon::new(1, d.path(), &other));
    let _listens = std::os::unix::net::UnixListener::bind(&other).unwrap();
    let t = std::time::Instant::now();
    let e = c.get::<Value>("/v1/health").unwrap_err();
    assert_eq!(e.code(), ErrorCode::InUse, "{e}");
    assert!(t.elapsed() < Duration::from_secs(10));
    assert!(
        !d.path().join("propel-serve.log").exists(),
        "nobody's log is moved"
    );
}

#[cfg(unix)]
/// A client of a Unix socket at `dir/s.sock` with short timeouts, and the listener.
fn quick(dir: &Path) -> (Client, std::os::unix::net::UnixListener) {
    let sock = dir.join("s.sock");
    let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let mut c = Client::with(Target::Unix(sock), None);
    c.timeout = Duration::from_millis(300);
    c.stream_idle = Duration::from_millis(300);
    (c, l)
}

#[cfg(unix)]
/// M4's first daemon hang, from the client's side: the socket accepts (systemd holds it, or
/// the daemon accepted and wedged) but nothing ever answers. The command fails, naming the
/// cause, instead of waiting forever.
#[test]
fn a_daemon_that_never_answers_is_unreachable_not_a_hang() {
    let d = tempfile::tempdir().unwrap();
    // Never accepted: the connection waits in the listen backlog, like systemd's socket.
    let (c, _l) = quick(d.path());
    let t = std::time::Instant::now();
    let e = c.get::<Value>("/v1/health").unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    let m = e.to_string();
    assert!(m.contains("GET /v1/health: no answer from the daemon in"), "{m}");
    assert!(m.contains("in 300 ms; is it wedged?"), "{m}");
    assert!(m.contains("journalctl -u propel.service"), "{m}");
    // A bridged user's way in is through the VM; a Linux user's is the host's journal.
    assert_eq!(
        m.contains("propel-engine vm shell -- journalctl"),
        cfg!(any(target_os = "macos", target_os = "windows")),
        "{m}"
    );
    // A stream waits for its head the same way.
    let e = c
        .stream::<()>("POST", "/v1/snapshots", None, |_| Ok(true))
        .unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(e.to_string().contains("POST /v1/snapshots: no answer"), "{e}");
}

#[cfg(unix)]
/// Serves each connection with `f` on its own thread (after reading the request head).
fn serve_unix(l: std::os::unix::net::UnixListener, f: fn(&mut std::os::unix::net::UnixStream)) {
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                while r.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                    line.clear();
                }
                f(&mut s);
            });
        }
    });
}

#[cfg(unix)]
#[test]
fn a_body_that_stops_coming_times_out() {
    let d = tempfile::tempdir().unwrap();
    let (c, l) = quick(d.path());
    serve_unix(l, |s| {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nPropel-Api: 1\r\nContent-Length: 10\r\n\r\n{\"a\"");
        std::thread::sleep(Duration::from_secs(3));
    });
    let e = c.get::<Value>("/v1/health").unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(
        e.to_string().contains("reading the daemon's answer: no answer"),
        "{e}"
    );
}

#[cfg(unix)]
#[test]
fn a_silent_stream_times_out_and_keepalives_keep_it_open() {
    let d = tempfile::tempdir().unwrap();
    let (c, l) = quick(d.path());
    // Keepalives (empty lines) every 100 ms for longer than the 300 ms idle limit, then a line.
    serve_unix(l, |s| {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nPropel-Api: 1\r\n\r\n");
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(100));
            let _ = s.write_all(b"\n");
        }
        let _ = s.write_all(b"{\"event\":\"result\"}\n");
    });
    let mut got = vec![];
    c.stream::<()>("POST", "/v1/snapshots", None, |l| {
        got.push(l.to_owned());
        Ok(true)
    })
    .unwrap();
    assert_eq!(got, ["{\"event\":\"result\"}"]);

    // One line, then silence: the stream fails once the idle limit passes.
    let d = tempfile::tempdir().unwrap();
    let (c, l) = quick(d.path());
    serve_unix(l, |s| {
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nPropel-Api: 1\r\n\r\n{\"event\":\"progress\"}\n");
        std::thread::sleep(Duration::from_secs(3));
    });
    let mut n = 0;
    let e = c
        .stream::<()>("POST", "/v1/snapshots", None, |_| {
            n += 1;
            Ok(true)
        })
        .unwrap_err();
    assert_eq!(n, 1);
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(
        e.to_string().contains("reading the daemon's stream: no answer"),
        "{e}"
    );
}

#[test]
fn other_read_errors_stay_what_they_are() {
    let r = |kind| {
        io_error(
            "h",
            "x",
            Duration::from_secs(1),
            &std::io::Error::from(kind),
            || PropelError::Internal("other".into()),
        )
    };
    assert_eq!(
        r(std::io::ErrorKind::WouldBlock).code(),
        ErrorCode::DaemonUnreachable
    );
    assert_eq!(
        r(std::io::ErrorKind::TimedOut).code(),
        ErrorCode::DaemonUnreachable
    );
    assert_eq!(r(std::io::ErrorKind::ConnectionReset).code(), ErrorCode::Internal);
}

#[test]
fn patience_only_ever_grows_the_timeout() {
    let c = Client::with(Target::Unix("/x.sock".into()), None);
    assert_eq!((c.timeout, c.stream_idle), (CALL_TIMEOUT, STREAM_IDLE));
    assert_eq!(c.patient(Duration::from_secs(5)).timeout, CALL_TIMEOUT);
    assert_eq!(
        c.patient(Duration::from_secs(3600)).timeout,
        Duration::from_secs(3600) + PATIENCE_MARGIN
    );
    assert_eq!(c.patient(Duration::MAX).timeout, Duration::MAX);
    assert_eq!(c.patient(Duration::from_secs(3600)).stream_idle, STREAM_IDLE);
}

#[test]
fn tcp_targets_that_dont_resolve_are_unreachable() {
    let c = Client::with(
        Target::Tcp {
            addr: "no-such-host.invalid:7171".into(),
            token: None,
        },
        None,
    );
    assert_eq!(
        c.get::<Value>("/v1/health").unwrap_err().code(),
        ErrorCode::DaemonUnreachable
    );
    // No port: not an address at all.
    let c = Client::with(
        Target::Tcp {
            addr: "127.0.0.1".into(),
            token: None,
        },
        None,
    );
    assert_eq!(
        c.get::<Value>("/v1/health").unwrap_err().code(),
        ErrorCode::DaemonUnreachable
    );
}
