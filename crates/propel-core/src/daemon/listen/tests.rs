use super::*;
use crate::daemon::fake::FakeBackend;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn the_propel_group_and_systemds_fds_are_read_from_their_sources() {
    let g = "root:x:0:\npropel:x:990:alice\npropelx:x:5:\nbad:x:nan:\n";
    assert_eq!(group_gid(g, "propel"), Some(990));
    assert_eq!(group_gid(g, "bad"), None);
    assert_eq!(group_gid(g, "nope"), None);
    assert_eq!(inherited_fds(Some("42"), Some("2"), 42), vec![3, 4]);
    assert!(inherited_fds(Some("41"), Some("2"), 42).is_empty(), "not ours");
    assert!(inherited_fds(None, Some("2"), 42).is_empty());
    assert!(inherited_fds(Some("42"), None, 42).is_empty());
    assert!(inherited_fds(Some("42"), Some("-3"), 42).is_empty());
    assert_eq!(inherited_fds(Some("42"), Some("999"), 42).len(), 64, "clamped");
}

#[test]
fn systemds_sockets_are_adopted_close_on_exec_and_anything_else_is_left_alone() {
    use std::os::fd::IntoRawFd;
    let d = tempfile::tempdir().unwrap();
    let unix = std::os::unix::net::UnixListener::bind(d.path().join("s.sock")).unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_addr = tcp.local_addr().unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (u, t, x) = (unix.into_raw_fd(), tcp.into_raw_fd(), udp.into_raw_fd());
    // A second Unix listener: only the first one is taken. On Linux, a connected stream isn't
    // a listener (SO_ACCEPTCONN); macOS can't tell, and systemd doesn't run there.
    let extra = std::os::unix::net::UnixListener::bind(d.path().join("t.sock")).unwrap();
    let e = extra.into_raw_fd();
    let (conn, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let c = conn.into_raw_fd();
    let fds = if cfg!(target_os = "linux") {
        vec![x, c, u, t, e]
    } else {
        vec![x, u, t, e]
    };
    let (got_unix, got_tcp) = adopt(fds);
    let (got_unix, got_tcp) = (got_unix.unwrap(), got_tcp.unwrap());
    let cloexec = |fd: RawFd| {
        // SAFETY: F_GETFD on an fd this test owns (still open: the listeners own them).
        unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
    };
    assert!(cloexec(u) && cloexec(t));
    // Each is the listener it was: a connection to its address is accepted on it.
    let _c = std::os::unix::net::UnixStream::connect(d.path().join("s.sock")).unwrap();
    got_unix.accept().unwrap();
    let _c = std::net::TcpStream::connect(tcp_addr).unwrap();
    got_tcp.accept().unwrap();
    // SAFETY: the fds adopt() didn't take are still this test's to close.
    unsafe {
        libc::close(x);
        libc::close(c);
        libc::close(e);
    }
    assert_eq!(adopt(Vec::new()).0.map(|_| ()), None);
}

#[test]
fn tokens_compare_in_constant_time_and_are_made_once() {
    assert!(ct_eq(b"abc", b"abc"));
    assert!(!ct_eq(b"abc", b"abd"));
    assert!(!ct_eq(b"abc", b"abcd"));
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("lib/api-token");
    let t = load_or_create_token(&p, None).unwrap();
    assert_eq!(t.len(), 64);
    assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
    let (_, mode) = modes(None);
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, mode);
    assert_eq!(load_or_create_token(&p, None).unwrap(), t, "kept");
    // A world-readable token (copied in by hand) is kept but made private again.
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(load_or_create_token(&p, None).unwrap(), t);
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, mode);
    // An empty file gets a new token; an unreadable one is an error.
    std::fs::write(&p, "\n").unwrap();
    assert_ne!(load_or_create_token(&p, None).unwrap(), t);
    let dir_as_file = d.path().join("lib");
    assert!(load_or_create_token(&dir_as_file, None).is_err());
}

#[test]
fn a_daemon_is_its_users_alone_unless_a_group_shares_it() {
    assert_eq!(modes(Some(1)), (0o660, 0o640));
    let alone = if crate::is_root() {
        (0o660, 0o640)
    } else {
        (0o600, 0o600)
    };
    assert_eq!(modes(None), alone);
}

#[test]
fn the_unix_socket_replaces_a_stale_file_but_never_a_live_daemon() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("run/propel.sock");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "stale").unwrap();
    let l = bind_unix(&p, None).unwrap();
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        modes(None).0
    );
    assert_eq!(
        family(std::os::fd::AsRawFd::as_raw_fd(&l)),
        Some(libc::AF_UNIX as libc::sa_family_t)
    );
    match bind_unix(&p, None) {
        Err(PropelError::InUse { kind, .. }) => assert_eq!(kind, "socket"),
        other => panic!("{other:?}"),
    }
    drop(l);
    // Nobody listens any more: replaced. (On macOS, std marks a new socket close-on-exec only
    // after creating it, so a child another test forks in that window can hold the listener
    // open a moment longer.)
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while let Err(e) = bind_unix(&p, None) {
        assert!(std::time::Instant::now() < end, "{e}");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(family(-1), None);
}

/// A daemon on a temp socket and a free TCP port, run until the returned sender fires.
struct Running {
    sock: PathBuf,
    addr: SocketAddr,
    token: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<Result<()>>>,
    _d: tempfile::TempDir,
}

fn start(fake: Arc<FakeBackend>, idle_exit: Option<Duration>) -> Running {
    let d = tempfile::tempdir().unwrap();
    let cfg = ListenConfig {
        unix: d.path().join("propel.sock"),
        http: Some("127.0.0.1:0".parse().unwrap()),
        token_path: d.path().join("api-token"),
        group: None,
        idle_exit,
        activation: false,
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let c = cfg.clone();
    let thread = std::thread::spawn(move || {
        run_until(
            fake,
            &c,
            async move {
                let _ = stop_rx.await;
            },
            move |a| ready_tx.send(a).unwrap(),
        )
    });
    let addr = ready_rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    Running {
        token: std::fs::read_to_string(&cfg.token_path)
            .unwrap()
            .trim()
            .to_owned(),
        sock: cfg.unix,
        addr,
        stop: Some(stop_tx),
        thread: Some(thread),
        _d: d,
    }
}

impl Running {
    fn stop(mut self) -> Result<()> {
        let _ = self.stop.take().unwrap().send(());
        self.thread.take().unwrap().join().unwrap()
    }

    /// Waits (up to 10 s) for the daemon to end by itself.
    fn exited(mut self) -> Result<()> {
        let t = std::time::Instant::now();
        while !self.thread.as_ref().unwrap().is_finished() {
            assert!(t.elapsed() < Duration::from_secs(10), "never exited");
            std::thread::sleep(Duration::from_millis(50));
        }
        self.thread.take().unwrap().join().unwrap()
    }

    fn running(&self) -> bool {
        !self.thread.as_ref().unwrap().is_finished()
    }
}

/// `curl -s -w '\n%{http_code}' args…`: (body, status).
fn curl(args: &[&str]) -> (String, u16) {
    let out = Command::new("curl")
        .args(["-s", "-w", "\n%{http_code}"])
        .args(args)
        .output()
        .expect("curl runs");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (body, code) = text.rsplit_once('\n').unwrap();
    (body.to_owned(), code.trim().parse().unwrap())
}

#[test]
fn curl_talks_to_the_unix_socket_and_the_token_guards_tcp() {
    let fake = FakeBackend::new();
    let d = start(fake.clone(), None);
    let sock = d.sock.to_str().unwrap().to_owned();
    // The Unix socket: no token needed.
    let (body, code) = curl(&["--unix-socket", &sock, "http://propel/v1/health"]);
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["api"],
        1
    );
    let (body, code) = curl(&[
        "--unix-socket",
        &sock,
        "-X",
        "POST",
        "-H",
        "content-type: application/json",
        "-d",
        r#"{"snapshot":"lp-demo","name":"from-curl"}"#,
        "http://propel/v1/instances",
    ]);
    assert_eq!(code, 201, "{body}");
    assert!(body.contains("\"name\":\"from-curl\""), "{body}");
    // TCP: 401 without the token or with a wrong one, 200 with it.
    let url = format!("http://{}/v1/health", d.addr);
    let (body, code) = curl(&[&url]);
    assert_eq!(code, 401, "{body}");
    assert!(body.contains("\"code\":\"unauthorized\""), "{body}");
    let (_, code) = curl(&["-H", "Authorization: Bearer nope", &url]);
    assert_eq!(code, 401);
    let auth = format!("Authorization: Bearer {}", d.token);
    let (body, code) = curl(&["-H", &auth, &url]);
    assert_eq!(code, 200, "{body}");
    let (_, code) = curl(&["-H", &auth, &format!("http://{}/v1/instances/from-curl", d.addr)]);
    assert_eq!(code, 200);
    // Stopping shuts the backend down and removes the socket.
    let sock_path = d.sock.clone();
    d.stop().unwrap();
    assert!(fake.state().calls.contains(&"shutdown".to_owned()));
    assert!(!sock_path.exists());
}

#[test]
fn an_idle_daemon_exits_by_itself_but_not_while_busy() {
    let fake = FakeBackend::new();
    fake.state().instances.push(crate::daemon::fake::instance(
        1,
        None,
        crate::daemon::fake::SNAPSHOT_ID,
    ));
    let d = start(fake.clone(), Some(Duration::from_millis(1)));
    // Busy (an instance runs): still up after a few idle checks.
    std::thread::sleep(Duration::from_millis(2500));
    assert!(d.running());
    fake.state().instances.clear();
    d.exited().unwrap();
    assert_eq!(
        fake.state().calls,
        ["shutdown"],
        "shut down once, before returning"
    );
}

#[test]
fn an_unused_daemon_that_is_asked_at_the_last_moment_stays() {
    let d = tempfile::tempdir().unwrap();
    let sock = d.path().join("propel.sock");
    let _l = bind_unix(&sock, None).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let ends = |unused: bool| {
        rt.block_on(async {
            tokio::join!(nobody_came(&sock, || unused), async {
                tokio::time::sleep(LAST_CALL / 5).await;
                assert!(!sock.exists(), "a new command must not find it");
            })
            .0
        })
    };
    assert!(!ends(false));
    std::os::unix::net::UnixStream::connect(&sock).expect("back");
    assert!(ends(true));
    unbind(&sock);
    assert_eq!(
        std::fs::read_dir(d.path()).unwrap().count(),
        0,
        "nothing left behind"
    );
}

/// It is asked by a command of another build, or an uninstall: only the daemon knows whether it is unused.
#[test]
fn a_daemon_that_is_asked_to_ends_if_it_is_unused() {
    let run = |fake: Arc<FakeBackend>, idle_exit| {
        let d = tempfile::tempdir().unwrap();
        let cfg = ListenConfig {
            unix: d.path().join("propel.sock"),
            http: None,
            token_path: d.path().join("api-token"),
            group: None,
            idle_exit,
            activation: false,
        };
        let asked = Arc::new(Notify::new());
        let (told, c) = (asked.clone(), cfg.clone());
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let told = || Told {
                stop: std::future::pending(),
                end_if_unused: told,
            };
            run_told(fake, &c, told, move |_| ready_tx.send(()).unwrap())
        });
        ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        (d, cfg.unix, asked, thread)
    };
    for idle_exit in [None, Some(Duration::from_secs(600))] {
        let fake = FakeBackend::new();
        fake.state().prepares_in_flight = 1;
        let (_d, sock, asked, thread) = run(fake.clone(), idle_exit);
        asked.notify_one();
        std::thread::sleep(END_IF_UNUSED_WITHIN + Duration::from_millis(100));
        assert!(!thread.is_finished() && sock.exists(), "a build runs");
        // Asked and answered: it doesn't end later, when it would be unused.
        fake.state().prepares_in_flight = 0;
        std::thread::sleep(Duration::from_millis(100));
        assert!(!thread.is_finished());
        // An answer that is only just over is no use.
        let (_, code) = curl(&["--unix-socket", sock.to_str().unwrap(), "http://p/v1/health"]);
        assert_eq!(code, 200);
        asked.notify_one();
        thread.join().unwrap().unwrap();
        assert!(!sock.exists());
        assert_eq!(fake.state().calls.last().unwrap(), "shutdown");
    }
}

/// Told to end, it is gone for whoever comes, and answers who was there before.
#[test]
fn a_daemon_takes_its_socket_away_before_it_stops_listening() {
    use std::io::{Read as _, Write as _};
    let fake = FakeBackend::new();
    let d = start(fake.clone(), None);
    let mut early = std::os::unix::net::UnixStream::connect(&d.sock).unwrap();
    let sock = d.sock.clone();
    let ended = std::thread::spawn(move || d.stop());
    while sock.exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    early
        .write_all(b"GET /v1/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    early.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(!fake.state().calls.contains(&"shutdown".to_owned()));
    ended.join().unwrap().unwrap();
}

#[test]
fn a_server_that_wakes_as_an_unused_daemon_ends_keeps_it() {
    let fake = FakeBackend::new();
    let d = start(fake.clone(), Some(Duration::from_millis(1)));
    let away = put_away(&d.sock);
    while !away.exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    // No request: a player's join, which only the backend knows of.
    fake.state().prepares_in_flight = 1;
    while away.exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(d.running() && d.sock.exists());
    assert!(!fake.state().calls.contains(&"shutdown".to_owned()));
    // Told to end in the middle of that, it leaves nothing either.
    fake.state().prepares_in_flight = 0;
    while !away.exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    let sock = d.sock.clone();
    d.stop().unwrap();
    assert!(!sock.exists() && !away.exists());
}

#[test]
fn a_background_disk_tier_or_a_build_alone_keeps_an_idle_daemon_up() {
    // Nothing but a disk tier being compressed: idle exit waits.
    let fake = FakeBackend::new();
    fake.state().disk_tiers_pending = 1;
    let d = start(fake.clone(), Some(Duration::from_millis(1)));
    std::thread::sleep(Duration::from_millis(2500));
    assert!(d.running(), "a pending disk tier blocks idle exit");
    assert!(!fake.state().calls.contains(&"shutdown".to_owned()));
    // The disk tier is done but a build runs: still up.
    {
        let mut s = fake.state();
        s.disk_tiers_pending = 0;
        s.prepares_in_flight = 1;
    }
    std::thread::sleep(Duration::from_millis(2500));
    assert!(d.running(), "a build in flight blocks idle exit");
    fake.state().prepares_in_flight = 0;
    d.exited().unwrap();
}

#[test]
fn a_signal_ends_a_daemon_with_an_idle_exit_and_a_shutdown_that_panics_is_an_error() {
    let d = start(FakeBackend::new(), Some(Duration::from_secs(3600)));
    d.stop().unwrap();
    // It isn't run a second time.
    let fake = FakeBackend::new();
    fake.state().shutdown_panics = true;
    let d = start(fake.clone(), Some(Duration::from_millis(1)));
    let sock = d.sock.clone();
    let e = d.exited().unwrap_err();
    assert!(e.to_string().contains("shutting the daemon down"), "{e}");
    assert_eq!(fake.state().calls, ["shutdown"]);
    assert!(!sock.exists());
}

#[test]
fn a_listener_that_cannot_open_shuts_the_backend_down_and_unbinds() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let d = tempfile::tempdir().unwrap();
    let cfg = ListenConfig {
        unix: d.path().join("propel.sock"),
        http: Some(taken.local_addr().unwrap()),
        token_path: d.path().join("api-token"),
        group: None,
        idle_exit: None,
        activation: false,
    };
    let fake = FakeBackend::new();
    let e = run_until(fake.clone(), &cfg, std::future::pending(), |_| {
        panic!("never ready")
    })
    .unwrap_err();
    assert!(e.to_string().contains("bind --http"), "{e}");
    assert_eq!(fake.state().calls, ["shutdown"]);
    assert!(!cfg.unix.exists(), "the socket it bound is gone");

    // A live daemon's socket is refused, and left alone.
    let live = bind_unix(&cfg.unix, None).unwrap();
    let cfg = ListenConfig { http: None, ..cfg };
    let e = run_until(fake.clone(), &cfg, std::future::pending(), |_| {
        panic!("never ready")
    })
    .unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
    assert!(cfg.unix.exists(), "another daemon's socket stays");
    drop(live);
}

#[test]
fn a_token_that_cannot_be_made_stops_the_daemon_and_the_first_answer_finds_the_token() {
    let d = tempfile::tempdir().unwrap();
    let cfg = ListenConfig {
        unix: d.path().join("propel.sock"),
        http: Some("127.0.0.1:0".parse().unwrap()),
        token_path: d.path().join("api-token"),
        group: None,
        idle_exit: None,
        activation: false,
    };
    // A token that can't be written: the daemon fails before the socket answers anything.
    std::fs::write(d.path().join("not-a-dir"), "").unwrap();
    let bad = ListenConfig {
        token_path: d.path().join("not-a-dir/api-token"),
        ..cfg.clone()
    };
    let fake = FakeBackend::new();
    run_until(fake.clone(), &bad, std::future::pending(), |_| {
        panic!("never ready")
    })
    .unwrap_err();
    assert_eq!(fake.state().calls, ["shutdown"]);
    assert!(!bad.unix.exists(), "the socket it bound is gone");

    // The first answer on the socket finds the token in place: poll from before the daemon
    // starts, without waiting for `ready`.
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let c = cfg.clone();
    let thread = std::thread::spawn(move || {
        run_until(
            FakeBackend::new(),
            &c,
            async move {
                let _ = stop_rx.await;
            },
            |_| {},
        )
    });
    let sock = cfg.unix.to_str().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (_, code) = curl(&["--unix-socket", sock, "http://propel/v1/health"]);
        if code == 200 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the socket never answered");
    }
    let token = std::fs::read_to_string(&cfg.token_path).expect("the token exists once the socket answers");
    assert_eq!(token.trim().len(), 64);
    let _ = stop_tx.send(());
    thread.join().unwrap().unwrap();
}

#[test]
fn the_daemon_ignores_sigpipe() {
    super::ignore_sigpipe();
    // SAFETY: a query (null new action) into a zeroed sigaction.
    let old = unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        assert_eq!(libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut old), 0);
        old
    };
    assert_eq!(old.sa_sigaction, libc::SIG_IGN);
}

#[test]
fn the_tcp_listener_serves_at_most_its_cap_of_connections_at_once() {
    use axum::serve::Listener as _;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let mut capped = Capped::new(l, 1);
        assert_eq!(capped.local_addr().unwrap().addr, addr);
        let _c1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut first, _) = capped.accept().await;
        let _c2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let short = std::time::Duration::from_millis(100);
        assert!(
            tokio::time::timeout(short, capped.accept()).await.is_err(),
            "the second waits while the first is open"
        );
        // The connection is usable through its permit.
        use tokio::io::AsyncWriteExt as _;
        first.write_all(b"x").await.unwrap();
        first.flush().await.unwrap();
        first.shutdown().await.unwrap();
        drop(first);
        let (_second, _) = tokio::time::timeout(std::time::Duration::from_secs(5), capped.accept())
            .await
            .expect("accepted once the first closed");
    });
    const { assert!(MAX_TCP_CONNECTIONS >= 64) };
}

#[test]
fn an_idle_tcp_connection_is_closed_but_a_request_in_flight_or_a_stream_keeps_it() {
    use axum::serve::Listener as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let mut capped = Capped::new(l, 1);

        // Connected, then silent (or trickling bytes: reads aren't progress): closed after
        // `TCP_IDLE`, and its permit goes to the next connection.
        let mut c1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut io, conn) = capped.accept().await;
        assert_eq!(conn.addr, c1.local_addr().unwrap());
        c1.write_all(b"G").await.unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(io.read(&mut buf).await.unwrap(), 1);
        let t = std::time::Instant::now();
        let e = io.read(&mut buf).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        assert!(t.elapsed() >= TCP_IDLE / 2, "{:?}", t.elapsed());
        drop(io);
        let _c2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut io, conn) = tokio::time::timeout(std::time::Duration::from_secs(5), capped.accept())
            .await
            .expect("the idle one's permit was handed back");

        // A request being served keeps it, however long.
        let serving = Serving::new(conn.state.clone());
        assert!(
            tokio::time::timeout(TCP_IDLE * 3, io.read(&mut buf))
                .await
                .is_err(),
            "still open while a request is served"
        );
        drop(serving);
        // And so do writes (a stream's keepalives) after it.
        for _ in 0..3 {
            io.write_all(b"\n").await.unwrap();
            assert!(
                tokio::time::timeout(TCP_IDLE / 2, io.read(&mut buf))
                    .await
                    .is_err()
            );
        }
        let e = tokio::time::timeout(TCP_IDLE * 4, io.read(&mut buf))
            .await
            .expect("closed once idle")
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    });
}

#[test]
fn a_tcp_request_without_the_token_closes_its_connection() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let r = rt.block_on(async {
        let app = axum::Router::new()
            .route("/x", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                Arc::<str>::from("t"),
                require_token,
            ));
        let req = axum::http::Request::builder()
            .uri("/x")
            .body(axum::body::Body::empty())
            .unwrap();
        tower::ServiceExt::oneshot(app, req).await.unwrap()
    });
    assert_eq!(r.status(), axum::http::StatusCode::UNAUTHORIZED);
    assert_eq!(r.headers()[axum::http::header::CONNECTION], "close");
}

/// Whether this is the process of its own that the test `name` needs, as a signal is for all of it. If not,
/// that has run by now, and well.
#[cfg(unix)]
fn in_own_process(name: &str) -> bool {
    const CHILD: &str = "PROPEL_TEST_OWN_PROCESS";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("daemon::listen::tests::{name}")])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}");
    false
}

#[cfg(unix)]
fn signal_myself(sig: libc::c_int) {
    // SAFETY: this process, which catches it.
    unsafe { libc::kill(libc::getpid(), sig) };
}

/// Whether the daemon is told to end.
#[cfg(unix)]
async fn ends(stop: impl Future<Output = ()>) -> bool {
    tokio::time::timeout(Duration::from_secs(5), stop).await.is_ok()
}

#[cfg(unix)]
#[test]
fn a_stop_that_came_before_the_daemon_listened_is_seen() {
    if !in_own_process("a_stop_that_came_before_the_daemon_listened_is_seen") {
        return;
    }
    crate::boot::catch_early_stop();
    signal_myself(libc::SIGTERM);
    crate::net::forward::testutil::wait_until(crate::boot::stopped_early);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async { assert!(ends(signals().stop).await) });
    assert!(!crate::boot::stop_requested(), "servers would end unsaved");
}

/// Every server ends on `stop_requested`: only the shutdown may set it, once the worlds are saved.
#[cfg(unix)]
#[test]
fn a_signal_leaves_the_servers_to_the_shutdown() {
    if !in_own_process("a_signal_leaves_the_servers_to_the_shutdown") {
        return;
    }
    crate::boot::catch_early_stop();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let told = signals();
        signal_myself(libc::SIGTERM);
        assert!(ends(told.stop).await);
        assert!(!crate::boot::stop_requested(), "servers would end unsaved");
        // Nor may one that comes while the worlds are being saved.
        for sig in [libc::SIGINT, libc::SIGTERM] {
            let mut caught = tokio::signal::unix::signal(sig.into()).unwrap();
            signal_myself(sig);
            caught.recv().await.unwrap();
            assert!(!crate::boot::stop_requested(), "signal {sig}");
        }
    });
}
