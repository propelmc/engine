//! `propel-engine connect`: the whole CLI against the fake daemon on its socket or TCP listener
//! (Linux), a scripted systemd, a hand-rolled daemon of another API version, and a fake `limactl`
//! whose VM runs the fake daemon (macOS; the WSL2 bridge shares every flow but its primitives).

use crate::ctx::Ctx;
use crate::testkit::{Daemon, FakeLima, Run, SHOW, Systemd, bridge, lima_socket, run_ctx};
use propel_core::Result;
use propel_core::setup::{SERVICE_PATH, SOCKET_PATH};
use propel_proto::ErrorCode;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

/// Firecracker's features, as the fake daemon reports them.
fn fc_features() -> Value {
    json!(propel_core::daemon::features(
        propel_proto::api::BackendId::Firecracker
    ))
}

/// `propel.service` and `propel.socket` installed in `ctx`'s sysroot.
fn install_units(ctx: &Ctx) {
    for rel in [SERVICE_PATH, SOCKET_PATH] {
        let p = ctx.system.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "").unwrap();
    }
}

fn connect(ctx: impl FnOnce() -> Result<Ctx>, args: &[&str]) -> Run {
    let mut a = vec!["connect"];
    a.extend_from_slice(args);
    run_ctx(ctx, &a)
}

// ---- Linux: the daemon's socket, --host ----

#[test]
fn a_running_daemon_on_its_socket_needs_no_token() {
    let d = Daemon::start();
    for extra in [&[][..], &["--no-start"]] {
        let mut args = vec!["--json"];
        args.extend_from_slice(extra);
        let r = connect(|| Ok(d.ctx()), &args);
        assert_eq!(r.code, 0, "{}", r.err);
        let sock = d.ctx().run_dir.join("propel.sock");
        assert_eq!(
            r.json(),
            json!({
                "api": 1,
                "running": true,
                "endpoint": format!("unix:{}", sock.display()),
                "token_file": null,
                "engine": {"version": env!("CARGO_PKG_VERSION"), "build_id": "fake"},
                "backend": "firecracker",
                "features": fc_features(),
            })
        );
    }
    // gVisor leaves out what it can't do.
    d.fake.state().backend = propel_proto::api::BackendId::Gvisor;
    let v = connect(|| Ok(d.ctx()), &["--json"]).json();
    assert_eq!(v["backend"], "gvisor");
    assert_eq!(
        v["features"],
        json!([
            "blobs",
            "guest.renew_entropy",
            "instances.metadata",
            "instances.owner",
            "networks",
            "plugins.resolve",
            "snapshots.cool",
            "snapshots.fail_on_log",
            "snapshots.prune_grace",
            "snapshots.wait_capacity"
        ])
    );
}

#[test]
fn over_tcp_it_names_the_token_file_never_the_token() {
    let d = Daemon::start();
    let host = format!("http://{}", d.http);
    let r = connect(|| Ok(d.ctx()), &["--json", "--host", &host]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["endpoint"], host);
    let file = d.ctx().propel_home.join(propel_core::daemon::listen::TOKEN_FILE);
    assert_eq!(v["token_file"], file.to_str().unwrap());
    assert_eq!(v["running"], true);
    assert!(!d.token.is_empty() && std::fs::read_to_string(&file).unwrap().contains(&d.token));
    for text in [&r.out, &r.err] {
        assert!(!text.contains(&d.token), "the token leaked: {text}");
    }
    // Human output names the file too.
    let r = connect(|| Ok(d.ctx()), &["--host", &host]);
    assert!(
        r.out.contains(&format!("token     {}", file.display())),
        "{}",
        r.out
    );
    assert!(!r.out.contains(&d.token));

    // A token from PROPEL_API_TOKEN is the caller's own: no file to name.
    let ctx = || {
        Ok(Ctx {
            api_token: Some(d.token.clone()),
            ..d.ctx()
        })
    };
    let r = connect(ctx, &["--json", "--host", &host]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["token_file"], Value::Null);
    assert!(!r.out.contains(&d.token));
    // A wrong token is the daemon's 401.
    let ctx = || {
        Ok(Ctx {
            api_token: Some("wrong".into()),
            ..d.ctx()
        })
    };
    let r = connect(ctx, &["--json", "--host", &host]);
    assert_eq!(r.code, 3, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::Unauthorized);
}

#[test]
fn no_start_never_wakes_an_inactive_service() {
    let d = Daemon::start();
    let sd = Systemd::new(Some("inactive"));
    let ctx = || {
        let ctx = Ctx {
            runner: Box::new(sd.clone()),
            ..d.ctx()
        };
        install_units(&ctx);
        Ok(ctx)
    };
    let r = connect(ctx, &["--json", "--no-start"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(
        (&v["running"], &v["backend"], &v["features"]),
        (&json!(false), &Value::Null, &json!([]))
    );
    assert_eq!(v["engine"]["build_id"], env!("PROPEL_BUILD_ID_RESOLVED"));
    assert_eq!(v["engine"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(v["endpoint"].as_str().unwrap().starts_with("unix:"));
    assert!(
        d.calls().is_empty(),
        "the socket was never touched: {:?}",
        d.calls()
    );
    assert_eq!(sd.lines(), [SHOW]);
    let r = connect(ctx, &["--no-start"]);
    assert_eq!(
        r.out,
        format!(
            "daemon    not running (the next request starts it)\nendpoint  unix:{}\n",
            d.ctx().run_dir.join("propel.sock").display()
        )
    );

    // A failed service is stopped too, and a stopping one (connecting would start it again).
    for state in ["failed", "deactivating"] {
        let sd = Systemd::new(Some(state));
        let ctx = || {
            let ctx = Ctx {
                runner: Box::new(sd.clone()),
                ..d.ctx()
            };
            install_units(&ctx);
            Ok(ctx)
        };
        assert_eq!(
            connect(ctx, &["--json", "--no-start"]).json()["running"],
            false,
            "{state}"
        );
        assert!(d.calls().is_empty(), "{state}");
    }

    // Active, activating, or a systemd that can't be asked: no answer that it is stopped, so
    // the daemon is.
    for state in [Some("activating"), None] {
        let sd = Systemd::new(state);
        let ctx = || {
            let ctx = Ctx {
                runner: Box::new(sd.clone()),
                ..d.ctx()
            };
            install_units(&ctx);
            Ok(ctx)
        };
        let r = connect(ctx, &["--json", "--no-start"]);
        assert_eq!(r.json()["running"], true, "{state:?}: {}", r.err);
    }
    let sd = Systemd::new(Some("active"));
    let ctx = || {
        let ctx = Ctx {
            runner: Box::new(sd.clone()),
            ..d.ctx()
        };
        install_units(&ctx);
        Ok(ctx)
    };
    let r = connect(ctx, &["--json", "--no-start"]);
    assert_eq!(r.json()["running"], true, "{}", r.err);
    let r = connect(ctx, &["--no-start"]);
    assert!(
        r.out.starts_with(&format!(
            "daemon    running propel-engine {} (build fake) on firecracker\n",
            env!("CARGO_PKG_VERSION")
        )) && r.out.contains("\nfeatures  blobs guest.renew_entropy "),
        "{}",
        r.out
    );
    assert_eq!(connect(ctx, &["-q"]).out, "");
}

#[test]
fn no_start_reports_a_silent_socket_as_not_running() {
    let dir = tempfile::tempdir().unwrap();
    // A session daemon (root, no systemd) would start on demand: nothing runs yet.
    let ctx = || {
        Ok(Ctx {
            autostart: true,
            ..Ctx::for_tests(dir.path())
        })
    };
    let r = connect(ctx, &["--json", "--no-start"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["running"], false);
    assert!(
        !dir.path().join("run/propel.sock").exists(),
        "no session daemon started"
    );
    // An explicit socket nothing listens on: a stale file, or none.
    let sock = dir.path().join("stale.sock");
    crate::testkit::stale_socket(&sock);
    for host in [sock.clone(), dir.path().join("absent.sock")] {
        let host = format!("unix:{}", host.display());
        let r = connect(
            || Ok(Ctx::for_tests(dir.path())),
            &["--json", "--no-start", "--host", &host],
        );
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.json()["running"], false);
        assert_eq!(r.json()["endpoint"], host);
        // Nothing starts a daemon there on demand.
        let r = connect(
            || Ok(Ctx::for_tests(dir.path())),
            &["--no-start", "--host", &host],
        );
        assert_eq!(r.out, format!("daemon    not running\nendpoint  {host}\n"));
    }
}

/// `--host` naming the socket `propel.socket` listens on is the default socket's case: a
/// stopped service is never woken.
#[test]
fn no_start_asks_systemd_for_its_socket_named_by_host() {
    let dir = tempfile::tempdir().unwrap();
    let sd = Systemd::new(Some("inactive"));
    let ctx = || {
        let ctx = Ctx {
            runner: Box::new(sd.clone()),
            ..Ctx::for_tests(dir.path())
        };
        install_units(&ctx);
        Ok(ctx)
    };
    let host = format!("unix:{}", propel_core::setup::DAEMON_SOCKET);
    let r = connect(ctx, &["--json", "--no-start", "--host", &host]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["running"], false);
    assert_eq!(sd.lines(), [SHOW]);
    let r = connect(ctx, &["--no-start", "--host", &host]);
    assert!(
        r.out
            .starts_with("daemon    not running (the next request starts it)\n"),
        "{}",
        r.out
    );
}

#[test]
fn without_setup_it_is_daemon_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    for args in [&["--json"][..], &["--json", "--no-start"]] {
        let r = connect(|| Ok(Ctx::for_tests(dir.path())), args);
        assert_eq!(r.code, 3, "{args:?}: {}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::DaemonUnreachable);
        let fix = if cfg!(target_os = "macos") {
            "`propel-engine setup`"
        } else {
            "sudo propel-engine setup"
        };
        assert!(e.message.contains(fix), "{}", e.message);
    }
    // A socket that can't be reached for another reason than nothing listening (here a path
    // too long for a socket address) is reported, not hidden.
    let host = format!("unix:{}", dir.path().join("x".repeat(200)).display());
    let r = connect(
        || Ok(Ctx::for_tests(dir.path())),
        &["--json", "--no-start", "--host", &host],
    );
    assert_eq!(r.code, 3, "{}", r.err);
}

/// A daemon that speaks API `api`: one `GET /v1/health` answered by hand, per connection.
fn other_api_daemon(api: u32) -> std::net::SocketAddr {
    use std::io::{BufRead, BufReader, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let body = json!({"status":"ok","version":"9.0.0","build_id":"future","api":api,
                "host":{"arch":"x86_64","env":"bare-metal","kernel":"k","cpu":"c","kvm":true},
                "memory_backing":{"mode":"hugetlb-2m","reason":"r"},
                "hugepages":{"policy":"dynamic","total":0,"free":0,"reserved":0,"baseline":0},
                "slots":{"total":8,"used":0},"instances":0,"prepares_in_flight":0,
                "assets":{"provider":"p","assets_hash":"sha256:00","firecracker":"1"}})
            .to_string();
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nPropel-Api: {api}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    addr
}

#[test]
fn a_daemon_of_another_api_is_version_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let host = format!("http://{}", other_api_daemon(2));
    let r = connect(|| Ok(Ctx::for_tests(dir.path())), &["--json", "--host", &host]);
    assert_eq!(r.code, 3, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::VersionMismatch);
    assert!(e.message.contains("API v2"), "{}", e.message);
    // One of this API predating features: running, none listed.
    let host = format!("http://{}", other_api_daemon(1));
    let r = connect(
        || Ok(Ctx::for_tests(dir.path())),
        &["--json", "--no-start", "--host", &host],
    );
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(
        (&v["running"], &v["features"], &v["engine"]["build_id"]),
        (&json!(true), &json!([]), &json!("future"))
    );
}

/// A bridged `--no-start` reports only a daemon this binary's clients can talk to, as Linux's.
#[test]
fn bridged_no_start_refuses_a_daemon_of_another_api() {
    let dir = tempfile::tempdir().unwrap();
    let mut b = crate::testkit::wsl_bridge(dir.path(), crate::testkit::FakeWsl::running("b1"), "b1");
    b.api = other_api_daemon(2).to_string();
    let r = connect(
        || {
            Ok(Ctx {
                bridge: Some(Arc::new(b.clone())),
                ..Ctx::for_tests(dir.path())
            })
        },
        &["--json", "--no-start"],
    );
    assert_eq!(r.code, 3, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::VersionMismatch);
}

// ---- macOS: the Lima bridge ----

struct Mac {
    dir: tempfile::TempDir,
    lima: Arc<FakeLima>,
    b: crate::lima::Bridge,
}

impl Mac {
    fn new(lima: impl FnOnce(&Path) -> Arc<FakeLima>) -> Mac {
        let dir = tempfile::tempdir().unwrap();
        let lima = lima(&lima_socket(dir.path()));
        lima.st().installs_build = Some("b1".into());
        let b = bridge(dir.path(), lima.clone(), "b1");
        Mac { dir, lima, b }
    }

    fn running(build: &str) -> Mac {
        Mac::new(|s| FakeLima::running(s, build))
    }

    fn stopped() -> Mac {
        let m = Mac::running("b1");
        m.lima.halt();
        m.lima.st().running = false;
        m
    }

    fn run(&self, args: &[&str]) -> Run {
        connect(
            || {
                Ok(Ctx {
                    bridge: Some(Arc::new(self.b.clone())),
                    ..Ctx::for_tests(self.dir.path())
                })
            },
            args,
        )
    }

    fn token(&self) -> std::path::PathBuf {
        self.dir.path().join(propel_core::daemon::listen::TOKEN_FILE)
    }

    fn mirrors(&self) -> usize {
        self.lima
            .calls()
            .iter()
            .filter(|c| c.contains("sudo cat"))
            .count()
    }
}

#[test]
fn bridged_it_mirrors_the_token_and_hands_out_the_tcp_api() {
    let m = Mac::running("b1");
    let r = m.run(&["--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json(),
        json!({
            "api": 1,
            "running": true,
            "endpoint": "http://127.0.0.1:7171",
            "token_file": m.token().to_str().unwrap(),
            "engine": {"version": env!("CARGO_PKG_VERSION"), "build_id": "b1"},
            "backend": "firecracker",
            "features": fc_features(),
        })
    );
    assert_eq!(std::fs::read_to_string(m.token()).unwrap(), "guest-token\n");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(m.token()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "owner-only");
    assert!(!r.out.contains("guest-token") && !r.err.contains("guest-token"));
    // Every start mirrors again (the token may have changed); a status check never does.
    assert_eq!(m.mirrors(), 1);
    assert_eq!(m.run(&["--json"]).code, 0);
    assert_eq!(m.mirrors(), 2);
    assert_eq!(m.run(&["--json", "--no-start"]).json()["running"], true);
    std::fs::remove_file(m.token()).unwrap();
    assert_eq!(m.run(&["--json", "--no-start"]).json()["running"], true);
    assert_eq!(m.mirrors(), 2);
    assert!(!m.token().exists());
}

#[test]
fn bridged_a_sleeping_vm_starts_unless_no_start() {
    let m = Mac::stopped();
    let r = m.run(&["--json", "--no-start"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(
        v,
        json!({
            "api": 1,
            "running": false,
            "endpoint": "http://127.0.0.1:7171",
            "token_file": m.token().to_str().unwrap(),
            "engine": {"version": env!("CARGO_PKG_VERSION"), "build_id": "b1"},
            "backend": null,
            "features": [],
        })
    );
    assert!(
        !m.lima.calls().iter().any(|c| c.starts_with("start")),
        "{:?}",
        m.lima.calls()
    );
    assert_eq!(m.mirrors(), 0);

    let r = m.run(&["--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["running"], true);
    assert!(
        r.err.contains("Starting propel-vm"),
        "progress on stderr: {}",
        r.err
    );
    assert!(m.lima.calls().iter().any(|c| c.starts_with("start")));
}

#[test]
fn bridged_a_busy_daemon_of_another_build_is_version_mismatch() {
    let m = Mac::running("old");
    m.lima.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let r = m.run(&["--json"]);
    assert_eq!(r.code, 3, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::VersionMismatch);
    // A status check reports it as it is.
    let r = m.run(&["--json", "--no-start"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        (&r.json()["running"], &r.json()["engine"]["build_id"]),
        (&json!(true), &json!("old"))
    );
    // Idle, it is upgraded in place.
    m.lima.fake.state().instances.clear();
    let r = m.run(&["--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["engine"]["build_id"], "b1");
}

/// `--no-start` changes nothing: an idle daemon of another build is reported, never upgraded,
/// and no lock is taken.
#[test]
fn bridged_no_start_never_upgrades_an_idle_daemon() {
    let m = Mac::running("old");
    let r = m.run(&["--json", "--no-start"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["engine"]["build_id"], "old");
    assert_eq!(
        m.lima.ssh_calls(),
        0,
        "no install, no token mirrored: {:?}",
        m.lima.calls()
    );
    assert!(
        !crate::bridge::VmBridge::lock_path(&m.b).exists(),
        "no lock taken"
    );
    assert_eq!(m.lima.fake.state().build_id.as_deref(), Some("old"));
    // A running VM whose daemon doesn't answer (yet): not running, nothing started.
    m.lima.halt();
    let r = m.run(&["--json", "--no-start"]);
    assert_eq!(r.json()["running"], false, "{}", r.err);
    assert!(!m.lima.calls().iter().any(|c| c.starts_with("start")));
}

#[test]
fn bridged_without_setup_is_daemon_unreachable() {
    let m = Mac::new(FakeLima::new);
    for args in [&["--json"][..], &["--json", "--no-start"]] {
        let r = m.run(args);
        assert_eq!(r.code, 3, "{}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::DaemonUnreachable);
        assert!(e.message.contains("propel-engine setup"), "{}", e.message);
    }
    assert!(!m.token().exists());
}

#[test]
fn a_failed_token_mirror_fails_connect() {
    let m = Mac::running("b1");
    m.lima.st().fail.push((
        "sudo cat",
        propel_core::PropelError::Internal("ssh: connection reset".into()),
    ));
    let r = m.run(&["--json"]);
    assert_eq!(r.code, 1, "{}", r.err);
    assert!(r.out.is_empty());
}
