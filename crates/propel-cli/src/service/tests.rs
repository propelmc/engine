//! A scripted systemd and journal, and whole commands against a socket whose service has just ended.

use super::*;
use crate::testkit::{run_ctx, short_dir};
use propel_core::{PropelError, Result};
use std::path::Path;
use std::sync::Mutex;

/// What the service of a refused `--memory-backing file-4k` leaves behind.
const FAILED: &str = "ActiveState=failed\nInvocationID=235ee4\nResult=exit-code\n";
const REFUSED: &str = "propel serve: starting\n\
    error[env_unsupported]: file-4k is not allowed on this host\n  hint: use --memory-backing auto\n";
const LOG: &str = "`sudo journalctl -u propel.service`";
const START: &str = "Once that is fixed, start it with `sudo systemctl start propel.socket`";

#[derive(Default)]
struct Machine {
    /// `None`: can't be asked.
    systemd: Option<&'static str>,
    journal: Option<&'static str>,
    asked: Mutex<Vec<String>>,
}

impl Runner for Machine {
    fn run(&self, argv: &[&str]) -> Result<()> {
        self.output(argv).map(drop)
    }

    fn output(&self, argv: &[&str]) -> Result<String> {
        self.asked.lock().unwrap().push(argv.join(" "));
        assert_eq!(argv[..2], ["timeout", ASK]);
        let said = match argv[2] {
            "systemctl" => self.systemd,
            "journalctl" => self.journal,
            other => panic!("{other}"),
        };
        said.map(str::to_owned)
            .ok_or_else(|| PropelError::Internal(format!("{} failed", argv[2])))
    }
}

fn host(systemd: Option<&'static str>, journal: Option<&'static str>) -> Arc<Machine> {
    Arc::new(Machine {
        systemd,
        journal,
        ..Machine::default()
    })
}

/// A machine with the service installed, whose commands reach its socket.
fn ctx(dir: &Path, host: &Arc<Machine>) -> Ctx {
    let mut ctx = Ctx::for_tests(dir);
    ctx.runner = host.clone();
    ctx.run_dir = ctx.host_run();
    let unit = ctx.system.path(SERVICE_PATH);
    for d in [&ctx.run_dir, unit.parent().unwrap()] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(unit, "").unwrap();
    ctx
}

#[test]
fn a_service_that_failed_says_its_own_last_error() {
    let h = host(Some(FAILED), Some(REFUSED));
    assert_eq!(
        Service(h.clone()).failure().unwrap(),
        format!(
            "the daemon failed: file-4k is not allowed on this host; hint: use --memory-backing auto \
             (its log: {LOG}). {START}"
        )
    );
    assert_eq!(
        *h.asked.lock().unwrap(),
        [
            "timeout 3 systemctl show -p ActiveState,Result,InvocationID propel.service",
            "timeout 3 journalctl -q --no-pager -o cat -n 50 _SYSTEMD_UNIT=propel.service _SYSTEMD_INVOCATION_ID=235ee4",
        ],
        "of that run alone"
    );
}

#[test]
fn without_an_error_of_its_own_there_is_the_result() {
    let only = |result: &str| {
        Some(format!(
            "the daemon failed (propel.service: {result}); {LOG} shows why. {START}"
        ))
    };
    // No right to read the journal (it answers with nothing, or fails), and no error in it.
    for journal in [Some(""), None, Some("propel serve: starting\n")] {
        assert_eq!(
            Service(host(Some(FAILED), journal)).failure(),
            only("exit-code"),
            "{journal:?}"
        );
    }
    // Which run it was isn't known; an error that it logged long before it was killed isn't why.
    for (systemd, result) in [
        (
            "ActiveState=failed\nInvocationID=\nResult=exit-code\n",
            "exit-code",
        ),
        (
            "ActiveState=activating\nInvocationID=1\nResult=oom-kill\n",
            "oom-kill",
        ),
    ] {
        let h = host(Some(systemd), Some(REFUSED));
        assert_eq!(Service(h.clone()).failure(), only(result));
        assert_eq!(h.asked.lock().unwrap().len(), 1, "the journal isn't asked");
    }
}

#[test]
fn a_service_that_runs_or_ended_well_has_not_failed() {
    for systemd in [
        Some("ActiveState=active\nInvocationID=1\nResult=success\n"),
        Some("ActiveState=active\nInvocationID=1\nResult=exit-code\n"),
        Some("ActiveState=inactive\nInvocationID=1\nResult=success\n"),
        Some("Result=exit-code\n"),
        Some(""),
        None,
    ] {
        assert_eq!(
            Service(host(systemd, Some(REFUSED))).failure(),
            None,
            "{systemd:?}"
        );
    }
}

#[test]
fn only_its_own_socket_is_the_services() {
    let d = tempfile::tempdir().unwrap();
    let h = host(None, None);
    let mut c = ctx(d.path(), &h);
    let its = unix(&c.host_run().join(SOCKET_FILE));
    assert!(Service::of(&c, None).is_some());
    assert!(Service::of(&c, Some(&its)).is_some());
    for other in [unix(Path::new("/x.sock")), Host::Http("127.0.0.1:1".into())] {
        assert!(Service::of(&c, Some(&other)).is_none(), "{other:?}");
    }
    // A daemon of one's own, in a run directory of its own.
    c.run_dir = d.path().join("own");
    assert!(Service::of(&c, None).is_none());
    assert!(Service::of(&c, Some(&its)).is_some());
    c.platform = Platform::Mac;
    assert!(Service::of(&c, Some(&its)).is_none());
    c.platform = Platform::Linux;
    std::fs::remove_file(c.system.path(SERVICE_PATH)).unwrap();
    assert!(Service::of(&c, Some(&its)).is_none(), "not installed");
}

fn unix(p: &Path) -> Host {
    Host::Unix(p.to_owned())
}

/// The socket listens still as the command comes, and the daemon ends with the request unread.
#[cfg(target_os = "linux")]
#[test]
fn a_command_whose_service_ends_under_it_says_why() {
    use std::io::Read;
    let ask = |systemd: &'static str, cmd: &[&str]| {
        let d = short_dir();
        let h = host(Some(systemd), Some(REFUSED));
        let c = ctx(d.path(), &h);
        let l = std::os::unix::net::UnixListener::bind(c.run_dir.join(SOCKET_FILE)).unwrap();
        let ends = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.read_exact(&mut [0]).unwrap();
        });
        let r = run_ctx(|| Ok(c), cmd);
        ends.join().unwrap();
        assert_eq!(r.code, 3, "{}", r.err);
        r.error().error
    };
    for cmd in [&["ls", "--json"][..], &["connect", "--json"]] {
        let e = ask(FAILED, cmd);
        assert_eq!(e.code, propel_proto::ErrorCode::DaemonUnreachable);
        assert!(
            e.message.contains("the daemon failed: file-4k is not allowed") && e.message.ends_with(START),
            "{}",
            e.message
        );
    }
    // Where the service is well, it is what it was.
    let e = ask("ActiveState=active\nResult=success\n", &["ls", "--json"]);
    assert!(e.message.contains("Connection reset by peer"), "{}", e.message);
}

/// systemd has given up on it and closed its socket.
#[test]
fn a_command_after_the_service_failed_says_why() {
    let d = short_dir();
    let h = host(Some(FAILED), Some(REFUSED));
    let r = run_ctx(|| Ok(ctx(d.path(), &h)), &["ls", "--json"]);
    let m = r.error().error.message;
    assert!(m.contains("the daemon failed: file-4k is not allowed"), "{m}");
    let h = host(Some("ActiveState=inactive\nResult=success\n"), None);
    let r = run_ctx(|| Ok(ctx(d.path(), &h)), &["ls", "--json"]);
    let m = r.error().error.message;
    assert!(m.contains("no daemon is running"), "{m}");
}

/// Who may not use the socket has to be told that, whatever the service does.
#[test]
fn a_missing_right_stays_the_reason() {
    let d = tempfile::tempdir().unwrap();
    let h = host(Some(FAILED), Some(REFUSED));
    let c = crate::client::Client::new(&ctx(d.path(), &h), None);
    let e = c.unreachable(&std::io::ErrorKind::PermissionDenied.into());
    assert!(!e.to_string().contains("the daemon failed"), "{e}");
    assert!(h.asked.lock().unwrap().is_empty());
}
