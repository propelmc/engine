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
    assert_eq!(Client::new(&ctx, None).autostart, Some(ctx.exe.clone()));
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
    assert!(e(std::io::ErrorKind::PermissionDenied).contains("sudo usermod -aG propel $USER"));
    assert!(e(std::io::ErrorKind::NotFound).contains("sudo systemctl start propel.socket"));
    assert!(e(std::io::ErrorKind::ConnectionRefused).contains("sudo propel-engine setup"));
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

#[cfg(unix)]
#[test]
fn a_session_daemon_that_dies_at_once_points_at_its_log() {
    let d = tempfile::tempdir().unwrap();
    let exe = d.path().join("propel");
    crate::testkit::write_exe(&exe, "#!/bin/sh\necho \"started with $*\" >&2\nexit 3\n");
    let sock = d.path().join("run/propel.sock");
    let c = Client::with(Target::Unix(sock.clone()), Some(exe));
    let e = c.get::<Value>("/v1/health").unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    let log = d.path().join("run/propel-serve.log");
    assert!(e.to_string().contains(&log.display().to_string()), "{e}");
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        text,
        format!(
            "started with serve --session --idle-exit {SESSION_IDLE_EXIT} --listen unix:{}\n",
            sock.display()
        )
    );
    // A binary that can't run at all.
    let c = Client::with(Target::Unix(sock), Some(d.path().join("missing")));
    assert!(
        c.get::<Value>("/")
            .unwrap_err()
            .to_string()
            .contains("starting `")
    );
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
    let c = Client::with(Target::Unix(d.path().join("propel.sock")), Some(exe));
    assert_eq!(
        c.get::<Value>("/v1/health").unwrap(),
        serde_json::json!({"up": true})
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
