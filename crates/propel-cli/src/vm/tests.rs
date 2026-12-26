//! `propel-engine vm …`, `doctor` and `setup` on Windows, and daemon commands through the bridge: the
//! whole CLI against a scripted `wsl.exe` whose `propel` distro runs a fake daemon ([`Pc`]).

use crate::ctx::HostSnapshot;
use crate::testkit::{Pc, Run};
use crate::wsl::Payload;
use crate::wsl::guest::{DIAGNOSE_SCRIPT, HOLD_SCRIPT, INSTALL_SCRIPT, IdleTimeout, idle_script};
use propel_core::PropelError;
use propel_core::daemon::fake::instance;
use propel_core::daemon::listen::TOKEN_FILE;
use propel_core::windows::WinFacts;
use propel_proto::ErrorCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WSL: Option<&str> = Some("WSL version: 2.3.26.0");

fn win_facts(build: &str, wsl: Option<&str>) -> HostSnapshot {
    HostSnapshot::Windows(WinFacts {
        windows_version: Some(format!("10.0.{build}.4602")),
        arch: "x86_64".into(),
        native_arch: None,
        wsl_exe: wsl.is_some(),
        wsl: wsl.map(str::to_owned),
    })
}

fn root_call(script: &str) -> String {
    format!("-d propel -u root --cd / --exec sh -c {script}")
}

/// Where the call starting with `c` is in what `wsl.exe` was asked.
fn at(p: &Pc, c: &str) -> usize {
    let calls = p.wsl.calls();
    calls
        .iter()
        .position(|x| x.starts_with(c))
        .unwrap_or_else(|| panic!("{c}: {calls:?}"))
}

fn terminated(p: &Pc) -> bool {
    p.wsl.calls().contains(&"--terminate propel".to_owned())
}

// ---- vm status / start / stop ----

#[test]
fn status_json_and_human() {
    let p = Pc::running("b1");
    let r = p.run(&["vm", "status", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(
        (v["name"].as_str(), v["status"].as_str()),
        (Some("propel"), Some("running"))
    );
    assert_eq!(v["distro_dir"], p.b.distro_dir.to_str().unwrap());
    assert_eq!(v["api"], format!("http://{}", p.b.api));
    assert_eq!(v["daemon"]["build_id"], "b1");
    assert_eq!(v["daemon"]["current"], true);
    assert_eq!(v["daemon"]["backend"], "firecracker");
    assert_eq!(v.get("daemon_error"), None);
    let r = p.run(&["vm", "status"]);
    assert!(
        r.out.starts_with("propel  running\n  daemon  propel-engine "),
        "{}",
        r.out
    );
    assert!(
        r.out.contains("(build b1), 0 instance(s), 0 build(s) running")
            && r.out.contains("  backend firecracker (KVM in WSL2"),
        "{}",
        r.out
    );
    assert_eq!(p.run(&["vm", "status", "-q"]).out, "");

    let p = Pc::running("old");
    assert!(
        p.run(&["vm", "status"])
            .out
            .contains("(build old, not this build's)")
    );
    let p = Pc::absent();
    assert_eq!(p.run(&["vm", "status", "--json"]).json()["status"], "absent");
    assert_eq!(
        p.run(&["vm", "status"]).out,
        "propel is not set up: `propel-engine setup` creates it.\n"
    );
    let p = Pc::running("b1").stopped();
    let r = p.run(&["vm", "status"]);
    assert!(
        r.out.contains("propel  stopped") && r.out.contains("daemon  starts with the distro"),
        "{}",
        r.out
    );
    p.wsl.st().running = true;
    assert!(p.run(&["vm", "status"]).out.contains("daemon  not answering: "));
    assert_eq!(p.wsl.sessions(), 0, "it starts nothing: {:?}", p.wsl.calls());
}

#[test]
fn start_starts_and_upgrades_and_needs_setup() {
    let p = Pc::running("old").stopped();
    let r = p.run(&["vm", "start", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["daemon"]["build_id"], "b1");
    assert!(
        r.err.contains("Starting the propel distro") && r.err.contains("Upgrading"),
        "{}",
        r.err
    );
    let r = Pc::absent().run(&["vm", "start", "--json"]);
    assert_eq!(r.code, 3);
    assert!(r.error().error.message.contains("propel-engine setup"));
}

#[test]
fn stop_guards_running_instances() {
    let p = Pc::running("b1");
    p.wsl.fake.state().instances = vec![instance(1, None, "snp")];
    let r = p.run(&["vm", "stop"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err
            .contains("runs 1 instance(s) and 0 build(s) (ins_01JQ8000000000000000000001)")
            && r.err.contains("propel-engine vm stop --force"),
        "{}",
        r.err
    );
    assert!(!terminated(&p));
    let r = p.run(&["vm", "stop", "--force", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["status"], "stopped");
    assert!(r.err.contains("Stopping propel…"), "{}", r.err);
    assert!(terminated(&p));
    // Stopped already: nothing to do. Absent: not found.
    p.wsl.st().calls.clear();
    assert_eq!(p.run(&["vm", "stop"]).code, 0);
    assert!(!terminated(&p));
    assert_eq!(Pc::absent().run(&["vm", "stop"]).code, 5);

    // What it is busy with besides instances: a build, a disk tier still being written (stopping
    // would lose the hot tier it reads), a push (stopping would cut it short).
    let p = Pc::running("b1");
    for (builds, disk, pushes, what) in [
        (1, 0, 0, "runs 0 instance(s) and 1 build(s);"),
        (
            0,
            2,
            0,
            "runs 0 instance(s) and 0 build(s), writing 2 disk tier(s);",
        ),
        (
            0,
            0,
            1,
            "runs 0 instance(s) and 0 build(s), pushing 1 snapshot(s);",
        ),
    ] {
        {
            let mut f = p.wsl.fake.state();
            f.prepares_in_flight = builds;
            f.disk_tiers_pending = disk;
            f.pushes_pending = pushes;
        }
        let r = p.run(&["vm", "stop"]);
        assert_eq!(r.code, 2, "{}", r.err);
        assert!(r.err.contains(what), "{}", r.err);
    }
    assert!(!terminated(&p));
    p.wsl.fake.state().pushes_pending = 0;
    // Snapshots that are only in its RAM, as their copy to the disk failed.
    p.wsl.fake.state().disk_tiers_failed = 1;
    let r = p.run(&["vm", "stop"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(
        r.err.contains("1 snapshot(s) in propel couldn't be copied"),
        "{}",
        r.err
    );
    assert!(!terminated(&p));
    p.wsl.fake.state().disk_tiers_failed = 0;
    assert_eq!(p.run(&["vm", "stop"]).code, 0);
}

#[test]
fn commands_that_change_the_distro_wait_for_the_lock() {
    let p = Pc::running("b1");
    let held = p.b.lock().unwrap();
    std::thread::scope(|s| {
        // `status` reads only; it never waits.
        assert_eq!(p.run(&["vm", "status"]).code, 0);
        let stop = s.spawn(|| p.run(&["vm", "stop", "--force"]));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!stop.is_finished());
        assert!(!terminated(&p));
        drop(held);
        let r = stop.join().unwrap();
        assert_eq!(r.code, 0, "{}", r.err);
    });
    assert!(terminated(&p));
    // A shell session doesn't keep it (the fake attaches instantly, so this checks that the lock is
    // free again afterwards).
    assert_eq!(p.run(&["vm", "shell"]).code, 0);
    drop(p.b.lock().unwrap());
}

// ---- shell / destroy / config / upgrade ----

#[test]
fn shell_attaches_and_passes_its_status() {
    let p = Pc::running("b1").stopped();
    let r = p.run(&["vm", "shell"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        p.wsl.calls()[1..],
        [
            format!("spawn {}", root_call(HOLD_SCRIPT)),
            "attach -d propel -u root --cd /".to_owned()
        ]
    );
    p.wsl.st().attach_status = 3;
    let r = p.run(&["vm", "shell", "--", "uname", "-a"]);
    assert_eq!(
        (r.code, r.err.as_str()),
        (3, ""),
        "the shell's own status, no error line"
    );
    at(&p, "attach -d propel -u root --cd / --exec uname -a");
    for (status, code) in [(300, 1), (-9, 1), (0, 0)] {
        p.wsl.st().attach_status = status;
        assert_eq!(p.run(&["vm", "shell"]).code, code, "{status}");
    }
    assert_eq!(Pc::absent().run(&["vm", "shell"]).code, 5);
}

#[test]
fn destroy_needs_force_and_cleans_up() {
    let p = Pc::running("b1");
    let r = p.run(&["vm", "destroy"]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("propel-engine vm destroy --force"), "{}", r.err);
    // What `--unregister` leaves: the directory, empty.
    std::fs::create_dir_all(&p.b.distro_dir).unwrap();
    let r = p.run(&["vm", "destroy", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "Deleted propel. `propel-engine setup` creates it again.\n");
    at(&p, "--unregister propel");
    assert!(!p.b.distro_dir.exists());
    assert!(!p.home().join(TOKEN_FILE).exists());
    let r = p.run(&["vm", "destroy", "--force", "--json"]);
    assert_eq!(r.json(), serde_json::json!({"name": "propel", "deleted": false}));
    assert_eq!(
        p.run(&["vm", "destroy", "--force"]).out,
        "propel doesn't exist; nothing to delete.\n"
    );
    assert_eq!(p.run(&["vm", "destroy", "--force", "-q"]).out, "");
    // A file that can't be removed (a directory in its place).
    std::fs::create_dir_all(p.home().join(TOKEN_FILE).join("x")).unwrap();
    assert_eq!(p.run(&["vm", "destroy", "--force"]).code, 1);
    // A `PROPEL_HOME` of the user's choosing: its `wsl` may hold their own files (another
    // distro's disk), kept with the directory.
    let p = Pc::running("b1");
    std::fs::create_dir_all(&p.b.distro_dir).unwrap();
    std::fs::write(p.b.distro_dir.join("other.vhdx"), b"theirs").unwrap();
    let r = p.run(&["vm", "destroy", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        std::fs::read(p.b.distro_dir.join("other.vhdx")).unwrap(),
        b"theirs"
    );
}

#[test]
fn config_sets_the_idle_timeout() {
    let p = Pc::running("b1");
    // No flag: the status.
    let r = p.run(&["vm", "config", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["status"], "running");
    assert_eq!(p.wsl.sessions(), 0);
    let r = p.run(&["vm", "config", "--idle-timeout", "15m"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.err.contains("Setting propel to stop after 15m unused"),
        "{}",
        r.err
    );
    let set = at(&p, &root_call(&idle_script("15m".parse().unwrap())));
    assert_eq!(
        p.wsl.calls()[set + 1],
        format!("spawn {}", root_call(HOLD_SCRIPT)),
        "held again"
    );
    let r = p.run(&["vm", "config", "--idle-timeout", "off", "-q"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    at(&p, &root_call(&idle_script(IdleTimeout::Off)));
    let r = p.run(&["vm", "config", "--idle-timeout", "0"]);
    assert!(r.err.contains("idle timeout off"), "{}", r.err);
    // Busy: refused, as the daemon's restart would end what runs.
    p.wsl.fake.state().prepares_in_flight = 1;
    let r = p.run(&["vm", "config", "--idle-timeout", "2h"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err.contains("runs 0 instance(s) and 1 build(s)") && r.err.contains("restarts its daemon"),
        "{}",
        r.err
    );
    p.wsl.fake.state().prepares_in_flight = 0;
    // Stopped: started for it.
    let p = p.stopped();
    p.wsl.st().calls.clear();
    let r = p.run(&["vm", "config", "--idle-timeout", "2h", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["status"], "running");
    assert!(at(&p, "spawn ") < at(&p, &root_call(&idle_script("2h".parse().unwrap()))));
    for bad in ["30s", "soon"] {
        assert_eq!(p.run(&["vm", "config", "--idle-timeout", bad]).code, 2, "{bad}");
    }
    // WSL2 sizes its own VM: who asks for it here learns where.
    p.wsl.st().calls.clear();
    for size in [
        &["--memory", "8"][..],
        &["--cpus", "4", "--disk", "80", "--idle-timeout", "2h"],
    ] {
        let r = p.run(&[&["vm", "config"], size].concat());
        assert_eq!(r.code, 2, "{size:?}");
        assert!(r.err.contains(r"%UserProfile%\.wslconfig"), "{}", r.err);
    }
    assert!(p.wsl.calls().is_empty(), "{:?}", p.wsl.calls());
}

/// Whoever reads the answer tells a PC that isn't set up by it.
#[test]
fn config_needs_a_distro_to_show_as_well() {
    for args in [&["--json"][..], &["--idle-timeout", "2h", "--json"]] {
        let r = Pc::absent().run(&[&["vm", "config"], args].concat());
        assert_eq!(r.code, 5, "{args:?}");
        assert_eq!(r.error().error.code, ErrorCode::NotFound);
    }
}

#[test]
fn config_upgrades_a_daemon_of_another_build_before_the_idle_timeout() {
    // The drop-in names this build's binary (`propel-engine`), which an older distro may lack: its
    // idle daemon is upgraded before the drop-in is written and the daemon restarted.
    let p = Pc::running("old");
    let r = p.run(&["vm", "config", "--idle-timeout", "2h"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("build old → b1"), "{}", r.err);
    assert_eq!(p.wsl.fake.state().build_id.as_deref(), Some("b1"));
    let idle = root_call(&idle_script("2h".parse().unwrap()));
    assert!(at(&p, &root_call(INSTALL_SCRIPT)) < at(&p, &idle));
    // Busy: refused as for any daemon command, nothing written.
    let p = Pc::running("old");
    p.wsl.fake.state().instances = vec![instance(1, None, "snp")];
    let r = p.run(&["vm", "config", "--idle-timeout", "2h", "--json"]);
    assert_eq!(r.code, 3, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::VersionMismatch);
    assert_eq!(p.wsl.sessions(), 0);
}

#[test]
fn upgrade_current_idle_busy_and_forced() {
    let p = Pc::running("b1");
    let r = p.run(&["vm", "upgrade"]);
    assert_eq!(r.code, 0);
    assert!(r.err.contains("already runs build b1"), "{}", r.err);
    assert_eq!(p.wsl.sessions(), 0);

    let p = Pc::running("old");
    p.wsl.fake.state().instances = vec![instance(1, None, "snp")];
    let r = p.run(&["vm", "upgrade", "--json"]);
    assert_eq!(r.code, 3);
    assert!(
        r.error()
            .error
            .message
            .contains("propel-engine vm upgrade --force")
    );
    let r = p.run(&["vm", "upgrade", "--force", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["daemon"]["build_id"], "b1");
    assert!(r.err.contains("build old → b1"), "{}", r.err);

    let mut p = Pc::running("old");
    p.b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    assert_eq!(p.run(&["vm", "upgrade"]).code, 8);
}

/// An upgrade that crash-looped `propel.service` into `start-limit-hit`: a plain `vm upgrade`
/// reports it within seconds (systemd's view and the log), and `--force` repairs it at once — no
/// 120 s health poll, a stopped distro started first.
#[test]
fn upgrade_force_repairs_a_dead_daemon_without_waiting() {
    let journal = [
        "propel-engine serve: only 1111 2 MiB pages could be freed of the 2112 one snapshot + one instance need",
        "propel.service: Start request repeated too quickly.",
    ];
    let quick = |t: Instant| assert!(t.elapsed() < Duration::from_secs(30), "{:?}", t.elapsed());
    let mut p = Pc::running("old");
    p.b.timing.ready = Duration::from_secs(120);
    p.wsl.crash(&journal);
    let t = Instant::now();
    let r = p.run(&["vm", "upgrade", "--json"]);
    quick(t);
    assert_eq!(r.error().error.code, ErrorCode::DaemonUnreachable, "{}", r.err);
    let msg = r.error().error.message;
    assert!(
        msg.contains("propel.service failed (start-limit-hit)")
            && msg.contains("only 1111 2 MiB pages")
            && msg.contains("propel-engine vm upgrade --force"),
        "{msg}"
    );
    // Any other command says the same, as fast.
    let t = Instant::now();
    let r = p.run(&["spawn", "x"]);
    quick(t);
    assert!(r.err.contains("start-limit-hit"), "{}", r.err);

    p.wsl.st().calls.clear();
    let r = p.run(&["vm", "upgrade", "--force", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let calls = p.wsl.calls();
    assert!(
        !calls.contains(&root_call(DIAGNOSE_SCRIPT)),
        "it never waited: {calls:?}"
    );
    assert_eq!(r.json()["daemon"]["build_id"], "b1");
    assert!(
        r.err
            .contains("Reinstalling the propel daemon in propel (build b1)…")
            && r.err.contains("✓ The daemon in propel runs build b1"),
        "{}",
        r.err
    );
    assert!(!p.wsl.st().crashed);
    // Repaired: the next command just works.
    assert_eq!(p.run(&["ls"]).code, 0);
    // Current: `--force` has nothing to do.
    p.wsl.st().calls.clear();
    let r = p.run(&["vm", "upgrade", "--force"]);
    assert!(r.err.contains("already runs build b1"), "{}", r.err);
    assert_eq!(p.wsl.sessions(), 0);

    // A stopped distro whose daemon dies at every start: started, then reinstalled right away.
    let mut p = Pc::running("old").stopped();
    p.b.timing.ready = Duration::from_secs(120);
    p.wsl.crash(&journal);
    let r = p.run(&["vm", "upgrade", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("Starting propel…"), "{}", r.err);
    assert!(at(&p, "spawn ") < at(&p, &root_call(INSTALL_SCRIPT)));
    // An absent distro can't be repaired: setup creates it.
    let r = Pc::absent().run(&["vm", "upgrade", "--force", "--json"]);
    assert_eq!(r.error().error.code, ErrorCode::NotFound, "{}", r.err);
    assert!(r.err.contains("propel-engine setup"), "{}", r.err);
}

/// `vm` messages on a live spinner: phases (`…`) get a timer, the rest is printed above it.
#[test]
fn progress_on_a_live_spinner() {
    let (buf, mut sp) = live_spinner();
    super::progress(&mut sp, "Upgrading the propel daemon in propel (build a → b1)…");
    assert_eq!(
        sp.phase(),
        Some("Upgrading the propel daemon in propel (build a → b1)")
    );
    std::thread::sleep(Duration::from_millis(30));
    super::progress(&mut sp, "✓ The daemon in propel runs build b1");
    assert_eq!(sp.phase(), None);
    super::progress(&mut sp, "Starting propel…");
    super::progress(&mut sp, "The daemon in propel already runs build b1.");
    assert_eq!(sp.phase(), None, "an informational line ends the phase");
    sp.clear();
    let text = buf.text();
    assert!(
        text.contains("Upgrading the propel daemon in propel (build a → b1)")
            && text.contains("The daemon in propel runs build b1")
            && text.contains("already runs build b1."),
        "{text}"
    );
}

/// A terminal's stderr (and stdout, the same terminal) in a test.
#[derive(Clone, Default)]
struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buf {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

fn live_term() -> crate::ui::Term {
    crate::ui::Term {
        live_err: true,
        ..crate::ui::Term::plain()
    }
}

/// A live spinner drawing into the returned buffer.
fn live_spinner() -> (Buf, crate::ui::Spinner<'static>) {
    let buf = Buf::default();
    let sp = crate::ui::Spinner::live(
        Box::new(buf.clone()),
        live_term(),
        Duration::from_millis(5),
        Duration::ZERO,
    );
    (buf, sp)
}

/// `vm` on a terminal: a phase that fails isn't shown as done (the error follows it), and
/// `vm destroy`'s result is printed once the spinner is gone, on a line of its own.
#[test]
fn a_live_spinner_never_marks_a_failure_done() {
    use crate::cli::VmCmd;
    let o = crate::Out {
        ui: live_term(),
        ..crate::Out::plain(false, false, 0)
    };
    let mut p = Pc::running("old");
    p.b.timing.ready = Duration::from_secs(60);
    p.b.timing.diagnose = Duration::from_millis(50);
    p.wsl.crash(&["exit 8"]);
    let (buf, mut sp) = live_spinner();
    let e = super::run_on(
        &mut sp,
        &p.b,
        &VmCmd::Upgrade { force: false },
        o,
        &mut buf.clone(),
        &mut std::io::sink(),
    )
    .unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    drop(sp);
    let text = buf.text();
    assert!(!text.contains('✓'), "{text}");

    let p = Pc::running("b1");
    let (buf, mut sp) = live_spinner();
    super::run_on(
        &mut sp,
        &p.b,
        &VmCmd::Destroy { force: true },
        o,
        &mut buf.clone(),
        &mut std::io::sink(),
    )
    .unwrap();
    drop(sp);
    let text = buf.text();
    let done = text.find("✓ Deleting propel").expect(&text);
    let result = text
        .find("Deleted propel. `propel-engine setup` creates it again.\n")
        .expect(&text);
    assert!(done < result, "{text}");
    // On a line of its own: after the finished phase and the cursor shown again.
    assert!(
        text[..result].trim_end_matches("\u{1b}[?25h").ends_with('\n'),
        "{text:?}"
    );
    assert!(text.ends_with("creates it again.\n"), "{text:?}");
}

// ---- doctor and setup ----

fn check<'a>(v: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| panic!("{id}: {v}"))
}

#[test]
fn doctor_adds_the_bridges_rows() {
    let on = |mut p: Pc| {
        p.probe = Some(win_facts("26100", WSL));
        p
    };
    let p = on(Pc::running("b1"));
    let r = p.run(&["doctor", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["host"]["os"], "windows");
    let ids: Vec<&str> = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "windows",
            "x86_64",
            "wsl",
            "linux_daemon",
            "propel",
            "daemon",
            "backend"
        ]
    );
    assert_eq!(
        check(&v, "linux_daemon")["summary"],
        "embedded (sha256 0123456789ab)"
    );
    assert_eq!(check(&v, "daemon")["summary"], "build b1, 0 instance(s)");
    let r = p.run(&["doctor"]);
    assert!(
        r.out.contains("Windows x64")
            && r.out.contains("Ready: this PC can run Propel")
            && r.out.contains("✓ WSL distro"),
        "{}",
        r.out
    );
    // A German Windows lists the distro `Wird ausgeführt`: still running, still ready.
    p.wsl.st().state = Some("Wird ausgeführt");
    let r = p.run(&["doctor"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("Ready: this PC can run Propel"), "{}", r.out);
    p.wsl.st().state = None;
    // gVisor in the distro: a warning with the nested-virtualization switch.
    p.wsl.fake.state().backend = propel_proto::api::BackendId::Gvisor;
    let r = p.run(&["doctor"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("nestedVirtualization=true"), "{}", r.out);

    // Another build: a warning with the fix.
    let v = on(Pc::running("old")).run(&["doctor", "--json"]).json();
    assert_eq!(check(&v, "daemon")["status"], "warn");
    assert_eq!(check(&v, "daemon")["fix"], "propel-engine vm upgrade");

    // Stopped: fine, it starts on demand; the daemon row is skipped.
    let p = on(Pc::running("b1").stopped());
    let v = p.run(&["doctor", "--json"]).json();
    assert!(
        check(&v, "propel")["summary"]
            .as_str()
            .unwrap()
            .ends_with("(asleep: the next command starts it)")
    );
    assert_eq!(check(&v, "daemon")["status"], "skip");
    // Running with nothing answering: a failure.
    p.wsl.st().running = true;
    let r = p.run(&["doctor", "--json"]);
    assert_eq!(r.code, 8);
    assert_eq!(check(&r.json(), "daemon")["status"], "fail");
    // Neither running nor stopped.
    p.wsl.st().state = Some("Converting");
    let v = p.run(&["doctor", "--json"]).json();
    assert_eq!(check(&v, "propel")["status"], "fail");
    assert_eq!(check(&v, "propel")["summary"], "propel is converting");

    // Not set up; a dev build without the payload.
    let mut p = on(Pc::absent());
    p.b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let r = p.run(&["doctor", "--json"]);
    assert_eq!(r.code, 0);
    let v = r.json();
    assert_eq!(check(&v, "propel")["fix"], "propel-engine setup");
    assert_eq!(check(&v, "linux_daemon")["status"], "warn");
    assert_eq!(
        check(&v, "linux_daemon")["fix"],
        "cargo xtask dist --target x86_64-pc-windows-msvc"
    );
    // A payload without a recorded digest (not built by build.rs).
    p.b.payload = Payload {
        bytes: b"x",
        sha256: None,
    };
    assert_eq!(
        check(&p.run(&["doctor", "--json"]).json(), "linux_daemon")["summary"],
        "embedded"
    );

    // No WSL: the bridge's rows are skipped, and wsl.exe is never asked.
    let mut p = Pc::absent();
    p.probe = Some(win_facts("26100", None));
    let r = p.run(&["doctor", "--json"]);
    assert_eq!(r.code, 8);
    let v = r.json();
    assert_eq!(check(&v, "propel")["status"], "skip");
    assert_eq!(check(&v, "daemon")["status"], "skip");
    assert!(p.wsl.calls().is_empty());
    // WSL failing: the distro's row says why.
    let p = on(Pc::running("b1"));
    std::fs::create_dir_all(&p.b.distro_dir).unwrap();
    std::fs::write(p.b.distro_dir.join(crate::wsl::DISK), b"").unwrap();
    p.wsl
        .st()
        .fail
        .push(("--list", PropelError::Internal("Wsl/Service/E_UNEXPECTED".into())));
    let v = p.run(&["doctor", "--json"]).json();
    assert_eq!(check(&v, "propel")["status"], "fail");
    assert!(
        check(&v, "propel")["summary"]
            .as_str()
            .unwrap()
            .contains("E_UNEXPECTED")
    );
}

#[test]
fn setup_end_to_end() {
    let mut p = Pc::absent();
    p.probe = Some(win_facts("26100", WSL));
    let r = p.run(&["setup", "--backend", "hvf"]);
    assert_eq!(r.code, 8, "{}", r.err);
    assert!(
        r.err.contains("needs macOS") && p.wsl.calls().is_empty(),
        "{}",
        r.err
    );
    let r = p.run(&["setup"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains("Windows x64")
            && r.out.contains("✓ propel     created and started\n")
            && r.out.contains("✓ Daemon     build b1 installed and running\n")
            && r.out.contains(&format!(
                "✓ API token  {} (for http://{})\n",
                p.home().join(TOKEN_FILE).display(),
                p.b.api
            )),
        "{}",
        r.out
    );
    assert!(
        r.out
            .contains("next: propel-engine init --accept-eula && propel-engine build && propel-engine spawn"),
        "{}",
        r.out
    );
    assert!(r.err.contains("· Creating the propel distro"), "{}", r.err);
    let r = p.run(&["setup", "--json"]);
    assert_eq!(r.code, 0);
    let v = r.json();
    assert_eq!(
        (v["created"].as_bool(), v["installed"].as_bool()),
        (Some(false), Some(false))
    );
    assert_eq!(v["platform"], "windows");
    assert_eq!(r.err, "", "--json keeps stderr clean");
    let r = p.run(&["setup", "-q"]);
    assert_eq!((r.code, r.out.as_str()), (0, ""));
    let r = p.run(&["setup"]);
    assert!(
        r.out.contains("✓ propel     already running") && r.out.contains("✓ Daemon     already build b1"),
        "{}",
        r.out
    );
    let mut stopped = Pc::running("b1").stopped();
    stopped.probe = p.probe.clone();
    let r = stopped.run(&["setup"]);
    assert!(r.out.contains("✓ propel     started"), "{}", r.out);

    // An old Windows never reaches wsl.exe.
    let mut p = Pc::absent();
    p.probe = Some(win_facts("17763", WSL));
    let r = p.run(&["setup"]);
    assert_eq!(r.code, 8, "{}", r.err);
    assert!(p.wsl.calls().is_empty());
}

// ---- daemon commands through the bridge ----

const SNAP: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";

/// The distro's daemon by its address, past the bridge.
fn direct(p: &Pc, args: &[&str]) -> Run {
    let url = p.b.url();
    p.run(&[&["--host", &url], args].concat())
}

#[test]
fn spawn_ls_and_reset_drop_direct_addresses_and_open_no_session() {
    let p = Pc::running("b1");
    let r = p.run(&["spawn", SNAP, "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["ports"][0]["host"], "127.0.0.1:25600");
    assert_eq!(v["ports"][0].get("direct"), None, "{v}");
    let r = p.run(&["ls", "--json"]);
    assert_eq!(r.json()[0]["ports"][0].get("direct"), None);
    let r = p.run(&["reset", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["ports"][0].get("direct"), None);
    let r = p.run(&["spawn", SNAP]);
    assert!(r.out.starts_with("✓ lp-demo-2   127.0.0.1:"), "{}", r.out);
    // Not even `wsl --list` once the daemon is up.
    assert!(p.wsl.calls().is_empty(), "{:?}", p.wsl.calls());
    // The same daemon past the bridge keeps them.
    let r = direct(&p, &["ls", "--json"]);
    assert_eq!(r.json()[0]["ports"][0]["direct"], "10.201.0.2:25565", "{}", r.err);
}

#[test]
fn a_command_starts_a_stopped_distro_with_one_status_line() {
    let p = Pc::running("b1").stopped();
    let r = p.run(&["snapshots", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.err, "· Starting the propel distro (WSL2, a few seconds)…\n");
    let p = p.stopped();
    let r = p.run(&["snapshots", "ls", "-q"]);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
}

#[test]
fn busy_mismatches_refuse_work_but_allow_draining() {
    let p = Pc::running("old");
    p.wsl.fake.state().instances = vec![instance(1, None, "snp")];
    let r = p.run(&["spawn", "x", "--json"]);
    assert_eq!(r.code, 3);
    assert_eq!(r.error().error.code, ErrorCode::VersionMismatch);
    let r = p.run(&["ls", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("warning: the daemon in propel is build old"));
    let r = p.run(&["kill", "--all"]);
    assert_eq!(r.code, 0, "{}", r.err);
    // Now idle: the next command upgrades it first.
    let r = p.run(&["ls"]);
    assert!(
        r.err
            .contains("Upgrading the propel daemon in propel (build old → b1)"),
        "{}",
        r.err
    );
    assert_eq!(p.wsl.fake.state().build_id.as_deref(), Some("b1"));
}

/// `ls`, `kill` and `ping` against a sleeping distro: answered from one `wsl --list`, never a
/// session (nothing can run in a stopped distro).
#[test]
fn ls_kill_and_ping_never_wake_a_sleeping_distro() {
    let p = Pc::running("b1").stopped();
    let none = "No instances. propel-engine spawn restores one.\n";
    let nothing = "No running instances.\n";
    for (args, out) in [
        (&["ls"][..], none),
        (&["ls", "--all"], none),
        (&["ls", "--snapshot", "lp-demo"], none),
        (&["ls", "--json"], "[]\n"),
        (&["kill"], nothing),
        (&["kill", "--all"], nothing),
        (&["kill", "--snapshot", "lp-demo"], nothing),
        (&["kill", "--json"], "[]\n"),
        (&["kill", "--all", "-q"], ""),
        (&["kill", "lp-demo-1", "--ignore-missing"], nothing),
        (&["kill", "a", "b", "--ignore-missing", "--json"], "[]\n"),
    ] {
        let r = p.run(args);
        assert_eq!((r.code, r.out.as_str(), r.err.as_str()), (0, out, ""), "{args:?}");
    }
    // A named instance can't be running: not found (exit 5).
    let r = p.run(&["kill", "lp-demo-1"]);
    assert_eq!(r.code, 5);
    assert!(
        r.err
            .contains("lp-demo-1 (propel is asleep, so no instance runs)"),
        "{}",
        r.err
    );
    let r = p.run(&["ping"]);
    assert_eq!(r.code, 5);
    assert!(
        r.err.contains("no running instance") && r.err.contains("propel-engine spawn"),
        "{}",
        r.err
    );
    let r = p.run(&["ping", "lp-demo-1", "--json"]);
    assert_eq!(r.code, 5);
    assert_eq!(r.error().error.code, ErrorCode::NotFound);
    // Even a daemon of another build in it stays asleep (no upgrade).
    p.wsl.fake.state().build_id = Some("old".into());
    assert_eq!(p.run(&["ls"]).code, 0);
    let calls = p.wsl.calls();
    assert!(calls.iter().all(|c| c == "--list --verbose"), "{calls:?}");
    assert!(!p.wsl.st().running, "still asleep");

    // An explicit --host skips the bridge (and so the shortcut): nothing listens there.
    assert_eq!(p.run(&["--host", "http://127.0.0.1:1", "ls"]).code, 3);
    // Absent: setup first. Awake: the daemon answers as usual (no instance to ping).
    assert_eq!(Pc::absent().run(&["ls"]).code, 3);
    let p = Pc::running("b1");
    let r = p.run(&["ping", "--json"]);
    assert_eq!(r.code, 5);
    assert_eq!(r.error().error.code, ErrorCode::NotFound);
    assert!(p.wsl.calls().is_empty());
}

#[test]
fn a_distro_out_of_memory_hints_at_wslconfig() {
    let p = Pc::running("b1");
    let refuse = |resource: &str| {
        p.wsl.fake.state().fail.insert(
            "spawn",
            PropelError::CapacityExhausted {
                unit: "pages".into(),
                resource: resource.into(),
                need: 1024,
                available: 0,
                retry_after_s: 5,
            },
        );
    };
    refuse("2 MiB hugepages (the pool grew to 0 of 1024 requested)");
    let r = p.run(&["spawn", SNAP]);
    assert_eq!(r.code, 7, "{}", r.err);
    assert!(r.err.contains("hint:  set memory=12GB under [wsl2]"), "{}", r.err);
    let r = p.run(&["spawn", SNAP, "--json"]);
    let d = r.error().error.details.unwrap();
    assert_eq!(d["hint"], crate::wsl::WSL_MEMORY_HINT);
    assert_eq!(d["retry_after_s"], 5, "the daemon's details are kept");
    // Out of instance slots: more memory wouldn't help.
    refuse("instances: all 8 of this daemon's slots are in use (propel-engine serve --max-instances)");
    let r = p.run(&["spawn", SNAP]);
    assert_eq!(r.code, 7);
    assert!(!r.err.contains("hint:"), "{}", r.err);
    // Through --host it is the daemon's own error.
    refuse("RAM for a 4 KiB guest");
    let r = direct(&p, &["spawn", SNAP]);
    assert_eq!(r.code, 7);
    assert!(!r.err.contains("hint:"), "{}", r.err);
}

#[test]
fn local_checks_come_before_the_distro() {
    let p = Pc::absent();
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("propel.toml"), "schema = 1\nbogus = 1\n").unwrap();
    assert_eq!(p.run(&["build", d.path().to_str().unwrap()]).code, 2);
    assert_eq!(p.run(&["spawn", "x", "--name", "Bad Name"]).code, 2);
    // An address ping needs no daemon. (Nobody listens there. Windows takes two seconds to find out.)
    let code = p.run(&["ping", "127.0.0.1:1", "--timeout", "100ms"]).code;
    assert_eq!(code, if cfg!(windows) { 4 } else { 5 });
    assert!(p.wsl.calls().is_empty(), "{:?}", p.wsl.calls());
    // A daemon command does need it.
    assert_eq!(p.run(&["ls"]).code, 3);
}

#[test]
fn build_uploads_local_inputs_through_the_bridge() {
    let p = Pc::running("b1");
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("plugins")).unwrap();
    std::fs::write(d.path().join("plugins/a.jar"), b"PK jar").unwrap();
    std::fs::write(
        d.path().join("propel.toml"),
        "name = \"demo\"\nplugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n",
    )
    .unwrap();
    let r = p.run(&["build", d.path().to_str().unwrap(), "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let calls = p.wsl.fake.state().calls.clone();
    assert!(calls.iter().any(|c| c.starts_with("put_blob")), "{calls:?}");
    assert_eq!(p.wsl.sessions(), 0);
}
