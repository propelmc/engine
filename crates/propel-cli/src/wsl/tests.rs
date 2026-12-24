//! The WSL2 bridge against a scripted `wsl.exe` ([`FakeWsl`]) whose `propel` distro runs a fake
//! daemon behind a loopback relay: every flow, on every platform the tests run on.

use super::*;
use crate::bridge::Policy;
use crate::ctx::{Ctx, HostSnapshot};
use crate::testkit::{FakeWsl, PAYLOAD, RootfsServer, Run, run_ctx, utf16, wsl_bridge};
use propel_core::duration::HumanDuration;
use propel_core::windows::WinFacts;
use propel_proto::ErrorCode;
use std::sync::atomic::Ordering;

/// The bridge's status lines, collected.
#[derive(Default)]
struct Said(Vec<String>);
impl Said {
    fn f(&mut self) -> impl FnMut(&str) + '_ {
        |m| self.0.push(m.to_owned())
    }
}

/// A Windows PC (this client is build `b1`) with a fake `wsl.exe`.
struct Pc {
    dir: tempfile::TempDir,
    wsl: Arc<FakeWsl>,
    b: WslBridge,
    rootfs: Arc<RootfsServer>,
    probe: Option<HostSnapshot>,
}

/// The shape a setup is handed (the Lima VM's: WSL2 ignores it).
const SHAPE: VmShape = VmShape {
    cpus: 4,
    memory_gib: 8,
    disk_gib: 60,
    nested: true,
};

/// The small rootfs a test setup downloads.
const ROOTFS: &[u8] = b"a fake ubuntu rootfs";

impl Pc {
    /// No `propel` distro yet.
    fn absent() -> Pc {
        Pc::with(FakeWsl::new())
    }

    /// A distro that runs a daemon of `build`, set up (its token mirrored).
    fn running(build: &str) -> Pc {
        let p = Pc::with(FakeWsl::running(build));
        p.b.mirror_token().unwrap();
        p.wsl.st().calls.clear();
        p.wsl.st().input.clear();
        p
    }

    fn with(wsl: Arc<FakeWsl>) -> Pc {
        wsl.st().installs_build = Some("b1".into());
        let dir = tempfile::tempdir().unwrap();
        let rootfs = Arc::new(RootfsServer {
            body: ROOTFS.to_vec(),
            ..RootfsServer::default()
        });
        let mut b = wsl_bridge(dir.path(), wsl.clone(), "b1");
        b.transport = rootfs.clone();
        b.rootfs = RootfsPin {
            url: "https://example.invalid/rootfs.tar.gz".into(),
            sha256: Sha256Hex::of(ROOTFS).to_string(),
            size: ROOTFS.len() as u64,
        };
        Pc {
            dir,
            wsl,
            b,
            rootfs,
            probe: None,
        }
    }

    /// The distro stopped (WSL stopped it once its daemon idled out).
    fn stopped(self) -> Pc {
        self.wsl.halt();
        self.wsl.st().running = false;
        self
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            bridge: Some(Arc::new(self.b.clone())),
            fake_probe: self.probe.clone(),
            ..Ctx::for_tests(self.dir.path())
        }
    }

    fn run(&self, args: &[&str]) -> Run {
        run_ctx(|| Ok(self.ctx()), args)
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }

    fn holders(&self) -> usize {
        self.wsl
            .calls()
            .iter()
            .filter(|c| c.starts_with("spawn "))
            .count()
    }
}

fn win_facts(build: &str, wsl: Option<&str>) -> HostSnapshot {
    HostSnapshot::Windows(WinFacts {
        windows_version: Some(format!("10.0.{build}.4602")),
        arch: "x86_64".into(),
        native_arch: None,
        wsl_exe: wsl.is_some(),
        wsl: wsl.map(str::to_owned),
        cpus: Some(16),
    })
}

fn root_call(script: &str) -> String {
    format!("-d propel -u root --cd / --exec sh -c {script}")
}

// ---- the scripts ----

#[test]
fn the_install_script_is_limas_with_wsls_dropin_after_a_systemd_check() {
    let t = IdleTimeout::default();
    let lima = crate::lima::INSTALL_SCRIPT
        .replace(&crate::lima::write_idle(t), &write_idle(t))
        .replace(crate::lima::IDLE_DROPIN, IDLE_DROPIN);
    let want = lima.replacen("set -e; ", &format!("set -e; {SYSTEMD_CHECK} "), 1);
    assert_eq!(
        INSTALL_SCRIPT, want,
        "wsl/install.sh = lima/install.sh + the check, WSL's drop-in"
    );
    assert!(INSTALL_SCRIPT.ends_with("systemctl restart propel.service\n"));
    assert!(!INSTALL_SCRIPT.trim_end().contains('\n'), "one line");
    assert!(
        !INSTALL_SCRIPT.contains("--idle-poweroff"),
        "WSL stops the distro itself"
    );
    assert!(INSTALL_SCRIPT.contains(&format!(
        "[ -e {IDLE_DROPIN} ] || {{ {}; fresh=1; }}",
        write_idle(t)
    )));
}

#[test]
fn the_idle_dropin_overrides_execstart_without_poweroff() {
    let d = idle_dropin(IdleTimeout::After(HumanDuration::from_secs(15 * 60)));
    assert!(d.starts_with("# Written by propel on Windows;"), "{d}");
    assert!(d.contains("# After 15m with no instance"), "{d}");
    assert!(
        d.ends_with("[Service]\nExecStart=\nExecStart=/usr/local/bin/propel-engine serve --idle-exit 15m\n")
    );
    let off = idle_dropin(IdleTimeout::Off);
    assert!(
        !off.contains("ExecStart"),
        "the unit's own `serve` (no idle exit): {off}"
    );
    assert!(off.contains("runs until propel-engine vm stop"));
    assert!(
        !d.contains('\'') && !off.contains('\''),
        "they travel in single quotes"
    );
    let s = idle_script(IdleTimeout::Off);
    assert!(
        s.starts_with("set -e; mkdir -p /etc/systemd/system/propel.service.d;"),
        "{s}"
    );
    assert!(s.ends_with("systemctl disable --quiet propel.service; systemctl restart propel.service"));
}

#[cfg(unix)]
#[test]
fn the_install_script_refuses_a_distro_without_systemd_and_installs_with_it() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().to_str().unwrap();
    let moved = |s: &str| {
        s.replace("/run/systemd/system", &format!("{root}/run/systemd/system"))
            .replace("/etc/systemd/system", &format!("{root}/etc"))
            .replace("/usr/local/bin", &format!("{root}/bin"))
            .replace("/tmp/propel-engine.new", &format!("{root}/propel.new"))
    };
    let run = || {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "systemctl() {{ echo \"systemctl $*\" >> {root}/log; }}; {}",
                moved(INSTALL_SCRIPT)
            ))
            .output()
            .unwrap()
    };
    std::fs::create_dir_all(d.path().join("bin")).unwrap();
    std::fs::write(
        d.path().join("propel.new"),
        format!("#!/bin/sh\necho \"propel-engine $*\" >> {root}/log\n"),
    )
    .unwrap();
    let out = run();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("systemd is not running in the propel distro"),
        "{out:?}"
    );
    assert!(!d.path().join("bin/propel-engine").exists(), "nothing installed");
    std::fs::create_dir_all(d.path().join("run/systemd/system")).unwrap();
    let out = run();
    assert!(out.status.success(), "{out:?}");
    let log = std::fs::read_to_string(d.path().join("log")).unwrap();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        [
            "propel-engine --quiet setup",
            "systemctl daemon-reload",
            "systemctl reset-failed propel.socket propel.service",
            "systemctl enable --quiet propel.service",
            "systemctl restart propel.service"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(d.path().join("etc/propel.service.d/wsl-idle.conf")).unwrap(),
        moved(&idle_dropin(IdleTimeout::default()))
    );
}

#[cfg(unix)]
#[test]
fn the_wsl_conf_script_writes_it_once() {
    let d = tempfile::tempdir().unwrap();
    let conf = d.path().join("wsl.conf");
    std::fs::write(&conf, crate::testkit::ROOTFS_WSL_CONF).unwrap();
    let script = wsl_conf_script().replace("/etc/wsl.conf", conf.to_str().unwrap());
    let run = || {
        let o = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
        String::from_utf8(o.stdout).unwrap()
    };
    assert_eq!(run(), "changed\n");
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), WSL_CONF);
    assert_eq!(run(), "", "already set: nothing to restart");
    std::fs::remove_file(&conf).unwrap();
    assert_eq!(run(), "changed\n", "a missing one is written");
}

/// A holder over a stub `systemctl` in `dir` (`start` sets the state file active and logs it),
/// with short sleeps.
#[cfg(target_os = "linux")]
fn holder(dir: &Path) -> std::process::Child {
    let root = dir.to_str().unwrap();
    let script = HOLD_SCRIPT
        .replace("/run/propel-hold.lock", &format!("{root}/hold.lock"))
        .replace("sleep 5", "sleep 0.05")
        .replace("flock -w 10", "flock -w 1");
    std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "systemctl() {{ case $1 in is-active) cat {root}/state;; start) echo active > {root}/state; echo \"systemctl $*\" >> {root}/log;; esac; }}; {script}"
        ))
        .spawn()
        .unwrap()
}

// `flock(1)` is util-linux's: the holder runs in the Linux distro, and macOS has none.
#[cfg(target_os = "linux")]
#[test]
fn the_holder_starts_the_daemon_and_lasts_as_long_as_it_runs() {
    let d = tempfile::tempdir().unwrap();
    let log = || std::fs::read_to_string(d.path().join("log")).unwrap();
    let mut first = holder(d.path());
    std::thread::sleep(Duration::from_millis(300));
    assert!(first.try_wait().unwrap().is_none(), "holds while the daemon runs");
    // A second holder starts the daemon too (it may have just idled out), then finds the lock
    // held by a holder that sees it running, and leaves.
    let mut second = holder(d.path());
    assert!(second.wait().unwrap().success());
    assert!(first.try_wait().unwrap().is_none());
    std::fs::write(d.path().join("state"), "inactive\n").unwrap();
    assert!(first.wait().unwrap().success(), "the idle exit ends it");
    assert_eq!(log(), "systemctl start propel.service\n".repeat(2));
}

/// The race of an idle exit and the next command: the daemon idled out while the holder
/// sleeps, and a command spawns a new holder before the old one looks again. Whichever keeps
/// the lock, the daemon is started and held, never left stopped.
#[cfg(target_os = "linux")]
#[test]
fn a_holder_spawned_after_an_idle_exit_always_leaves_the_daemon_held() {
    let d = tempfile::tempdir().unwrap();
    let mut first = holder(d.path());
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(d.path().join("state"), "inactive\n").unwrap();
    let mut second = holder(d.path());
    std::thread::sleep(Duration::from_millis(1500));
    let running = [first.try_wait().unwrap(), second.try_wait().unwrap()]
        .iter()
        .filter(|s| s.is_none())
        .count();
    assert_eq!(running, 1, "exactly one holder keeps the distro up");
    assert_eq!(
        std::fs::read_to_string(d.path().join("state")).unwrap(),
        "active\n"
    );
    std::fs::write(d.path().join("state"), "inactive\n").unwrap();
    assert!(first.wait().unwrap().success() && second.wait().unwrap().success());
}

/// Only a state of a running daemon holds: a systemd that answers nothing (not booted, its bus
/// gone) or `unknown` ends the holder instead of keeping the distro up for nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_holder_never_holds_on_an_unknown_state() {
    for state in ["", "unknown\n"] {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_str().unwrap();
        let script = HOLD_SCRIPT
            .replace("/run/propel-hold.lock", &format!("{root}/hold.lock"))
            .replace("sleep 5", "sleep 0.05");
        std::fs::write(d.path().join("state"), state).unwrap();
        let st = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "systemctl() {{ case $1 in is-active) cat {root}/state;; esac; }}; {script}"
            ))
            .status()
            .unwrap();
        assert!(st.success(), "{state:?}");
    }
}

/// The piped payload is checked in the distro before the install script runs on it.
#[cfg(target_os = "linux")]
#[test]
fn the_staged_payload_is_checked_against_its_sha256() {
    let d = tempfile::tempdir().unwrap();
    let staged = d.path().join("propel.new");
    let stage = |sha: &str, input: &[u8]| {
        use std::io::Write;
        let mut c = std::process::Command::new("sh")
            .arg("-c")
            .arg(stage_script(sha).replace(GUEST_STAGING, staged.to_str().unwrap()))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        c.wait().unwrap().success()
    };
    let sha = Sha256Hex::of(b"binary").to_string();
    assert!(stage(&sha, b"binary"));
    assert_eq!(std::fs::read(&staged).unwrap(), b"binary");
    assert!(!stage(&sha, b"bina"), "a truncated pipe is refused");
}

#[test]
fn long_arguments_are_shortened_in_messages() {
    let long = "x".repeat(100);
    assert_eq!(
        show_args(&["-d", "propel", &long]),
        format!("-d propel {}…", "x".repeat(40))
    );
    assert_eq!(show_args(&["--list", "--verbose"]), "--list --verbose");
}

// ---- listing ----

#[test]
fn the_list_is_read_in_english_and_localized() {
    let list = |state: &str| WslDistro {
        name: "propel".into(),
        state: state.into(),
        version: 2,
        default: false,
    };
    let m = machine_of(&list("Running"), None);
    assert_eq!((m.status.as_str(), m.running, m.asleep), ("running", true, false));
    let m = machine_of(&list("Stopped"), None);
    assert_eq!((m.running, m.asleep), (false, true));
    assert_eq!(
        (m.cpus, m.memory, m.disk),
        (None, None, None),
        "WSL2 sizes its VM"
    );
    let m = machine_of(&list("Installing"), None);
    assert_eq!((m.running, m.asleep), (false, false), "busy, not asleep");
    // German: `Wird ausgeführt` / `Beendet`; the running list decides.
    let names = vec!["propel".to_owned()];
    let m = machine_of(&list("Wird ausgeführt"), Some(&names));
    assert_eq!(
        (m.status.as_str(), m.running, m.asleep),
        ("running", true, false),
        "the status the doctor and `vm status` decide on, not the localized word"
    );
    let m = machine_of(&list("Beendet"), Some(&[]));
    assert_eq!((m.status.as_str(), m.running, m.asleep), ("stopped", false, true));
    assert!(known_state("STOPPED") && !known_state("Beendet"));
}

#[test]
fn machine_lists_the_distro_and_refuses_wsl1() {
    let p = Pc::absent();
    assert_eq!(
        p.b.machine().unwrap(),
        None,
        "`--list` fails with no distro at all"
    );
    p.wsl.st().other = true;
    assert_eq!(p.b.machine().unwrap(), None, "another distro only");
    let p = Pc::running("b1");
    let m = p.b.machine().unwrap().unwrap();
    assert_eq!((m.status.as_str(), m.running), ("running", true));
    assert_eq!(
        p.wsl.calls(),
        ["--list --verbose"],
        "an English state needs one call"
    );
    p.wsl.st().other = true;
    assert!(p.b.machine().unwrap().unwrap().running, "behind another distro");
    // A localized state: asked again, locale-free.
    p.wsl.st().state = Some("Wird ausgeführt");
    p.wsl.st().calls.clear();
    assert!(p.b.machine().unwrap().unwrap().running);
    assert_eq!(p.wsl.calls(), ["--list --verbose", "--list --running --quiet"]);
    p.wsl.st().wsl_version = 1;
    let e = p.b.machine().unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("wsl --set-version propel 2"), "{e}");
    // wsl.exe itself missing is not "not set up".
    p.wsl.st().missing = true;
    assert_eq!(p.b.machine().unwrap_err().code(), ErrorCode::EnvUnsupported);
    // Nor is a failing list while the distro's disk is there (WSL's service failed): that is
    // the error, never an invitation to import it again.
    let p = Pc::absent();
    p.wsl.st().fail.push((
        "--list --verbose",
        PropelError::Internal("Wsl/Service/E_UNEXPECTED".into()),
    ));
    assert_eq!(p.b.machine().unwrap(), None, "no disk: nothing set up");
    std::fs::create_dir_all(&p.b.distro_dir).unwrap();
    std::fs::write(p.b.distro_dir.join(DISK), b"").unwrap();
    let e = p.b.machine().unwrap_err();
    assert!(e.to_string().contains("E_UNEXPECTED"), "{e}");
}

#[test]
fn wsl_output_in_utf16_is_decoded_like_utf8() {
    let text = "  NAME      STATE           VERSION\n* propel    Running         2\n";
    let d = propel_core::windows::parse_list_verbose(&decode_output(&utf16(text)));
    assert_eq!(d, propel_core::windows::parse_list_verbose(text));
    assert_eq!(
        (d[0].name.as_str(), d[0].default, d[0].version),
        ("propel", true, 2)
    );
}

// ---- ensure: health, start, handshake ----

#[test]
fn a_current_daemon_costs_one_request() {
    let p = Pc::running("b1");
    let h =
        p.b.ensure(Policy::Strict, &mut |_| panic!("no status line"))
            .unwrap();
    assert_eq!(h.build_id, "b1");
    assert!(p.wsl.calls().is_empty(), "{:?}", p.wsl.calls());
    let c = p.b.client();
    assert!(c.bridged, "a bridged client drops `direct` addresses");
}

#[test]
fn a_stopped_distro_is_started_by_a_holder() {
    let p = Pc::running("b1").stopped();
    let mut said = Said::default();
    let h = p.b.ensure(Policy::Strict, &mut said.f()).unwrap();
    assert_eq!(h.build_id, "b1");
    assert_eq!(said.0, ["Starting the propel distro (WSL2, a few seconds)…"]);
    assert_eq!(
        p.wsl.calls(),
        [
            "--list --verbose".to_owned(),
            format!("spawn {}", root_call(HOLD_SCRIPT))
        ]
    );
}

#[test]
fn a_running_distro_whose_daemon_idled_out_gets_it_started() {
    let p = Pc::running("b1");
    p.wsl.halt();
    let mut said = Said::default();
    p.b.ensure(Policy::Strict, &mut said.f()).unwrap();
    assert_eq!(said.0, ["Starting the propel daemon in propel…"]);
    assert_eq!(p.holders(), 1);
}

#[test]
fn nothing_set_up_is_daemon_unreachable_with_the_fix() {
    let p = Pc::absent();
    let e = p.b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(
        e.to_string()
            .contains("propel doesn't exist yet: run `propel-engine setup`"),
        "{e}"
    );
    assert!(e.to_string().contains(&p.b.host()), "{e}");
}

#[test]
fn ensure_awake_leaves_a_stopped_distro_asleep() {
    let p = Pc::running("b1").stopped();
    assert!(
        p.b.ensure_awake(Policy::Lenient, &mut |_| panic!("no start"))
            .unwrap()
            .is_none()
    );
    assert_eq!(p.wsl.calls(), ["--list --verbose"]);
    assert_eq!(p.holders(), 0);
    let p = Pc::running("b1");
    assert!(p.b.ensure_awake(Policy::Lenient, &mut |_| {}).unwrap().is_some());
}

#[test]
fn an_idle_daemon_of_another_build_is_upgraded_through_stdin() {
    let p = Pc::running("old");
    let mut said = Said::default();
    let h = p.b.ensure(Policy::Strict, &mut said.f()).unwrap();
    assert_eq!(h.build_id, "b1");
    assert_eq!(
        said.0,
        [
            "Upgrading the propel daemon in propel (build old → b1)…",
            "✓ The daemon in propel runs build b1"
        ]
    );
    let calls = p.wsl.calls();
    let staged = root_call(&stage_script(PAYLOAD.sha256.unwrap()));
    let i = calls.iter().position(|c| *c == staged).unwrap();
    assert_eq!(p.wsl.st().input[i], PAYLOAD.bytes, "the payload, piped");
    assert_eq!(calls[i + 1], root_call(INSTALL_SCRIPT));
    assert_eq!(
        calls[i + 2],
        format!("spawn {}", root_call(HOLD_SCRIPT)),
        "held for the new daemon"
    );
}

#[test]
fn a_busy_daemon_of_another_build_is_refused_or_tolerated() {
    let p = Pc::running("old");
    p.wsl.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let e = p.b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    let remedy = e.details().unwrap()["remedy"].as_str().unwrap().to_owned();
    assert!(
        remedy.contains("1 instance(s)") && remedy.contains("propel-engine vm upgrade --force"),
        "{remedy}"
    );
    let mut said = Said::default();
    assert_eq!(
        p.b.ensure(Policy::Lenient, &mut said.f()).unwrap().build_id,
        "old"
    );
    assert!(
        said.0[0].starts_with("warning: the daemon in propel is build old"),
        "{:?}",
        said.0
    );
    assert_eq!(p.wsl.sessions(), 0, "nothing installed");
}

#[test]
fn a_dev_build_without_the_payload_cant_upgrade() {
    let mut p = Pc::running("old");
    p.b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let e = p.b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    let remedy = e.details().unwrap()["remedy"].as_str().unwrap().to_owned();
    assert_eq!(
        remedy,
        "this dev build can't upgrade it: `cargo xtask dist --target x86_64-pc-windows-msvc`"
    );
    let e = p.b.require_payload().unwrap_err();
    assert!(
        e.to_string()
            .contains("without the linux-x86_64 daemon the WSL distro runs"),
        "{e}"
    );
    // An upgrade from a payload of another build: refused after the install.
    let mut p = Pc::running("old");
    p.wsl.st().installs_build = Some("other".into());
    p.b.timing.ready = Duration::from_millis(200);
    let e = p.b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    assert!(
        e.details().unwrap()["remedy"]
            .as_str()
            .unwrap()
            .contains("linux-x86_64 propel-engine is of another build")
    );
}

#[test]
fn a_new_token_is_mirrored_on_401() {
    let p = Pc::running("b1");
    std::fs::write(p.home().join(TOKEN_FILE), "stale\n").unwrap();
    assert_eq!(p.b.health().unwrap().build_id, "b1");
    assert_eq!(
        std::fs::read_to_string(p.home().join(TOKEN_FILE)).unwrap().trim(),
        p.wsl.guest_token()
    );
    assert_eq!(p.wsl.calls(), [root_call(&format!("cat {GUEST_TOKEN}"))]);
    // No token in the distro: the 401 stands (a mirror that fails is the error).
    std::fs::write(p.home().join(TOKEN_FILE), "stale\n").unwrap();
    std::fs::remove_file(&p.wsl.token).unwrap();
    assert!(p.b.health().is_err());
}

#[test]
fn a_crash_looping_daemon_ends_the_wait_with_its_journal() {
    let p = Pc::running("b1");
    p.wsl
        .crash(&["propel-engine serve: no /dev/kvm", "propel-engine serve: exit 8"]);
    let e = p.b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    let m = e.to_string();
    assert!(
        m.contains("propel.service failed (start-limit-hit) in propel"),
        "{m}"
    );
    assert!(
        m.contains("propel-engine serve: exit 8") && m.contains("propel-engine vm upgrade --force"),
        "{m}"
    );
    // `vm upgrade --force` reinstalls (the install script resets it).
    let r = p.run(&["vm", "upgrade", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(p.b.health().is_ok());
}

#[test]
fn a_daemon_that_never_answers_times_out() {
    let mut p = Pc::running("b1");
    p.wsl.halt();
    p.wsl.st().dead_starts = 100;
    p.b.timing.ready = Duration::from_millis(100);
    let e = p.b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(
        e.to_string().contains("no answer from the daemon in propel"),
        "{e}"
    );
}

// ---- setup ----

#[test]
fn setup_imports_configures_installs_and_mirrors() {
    let p = Pc::absent();
    let mut said = Said::default();
    let r = p.b.setup(SHAPE, false, &mut said.f()).unwrap();
    assert_eq!(
        (r.platform, r.created, r.started, r.installed, r.build_id.as_str()),
        ("windows", true, true, true, "b1")
    );
    assert_eq!(r.vm.status, "running");
    assert_eq!(r.vm.distro_dir.as_deref(), Some(p.b.distro_dir.as_path()));
    assert_eq!(r.vm.api, Some(format!("http://{}", p.b.api)));
    assert_eq!(
        r.vm.daemon.as_ref().unwrap().backend.as_deref(),
        Some("firecracker")
    );
    assert_eq!(
        said.0[0],
        "Downloading Ubuntu 24.04 for the propel distro (0 MiB, once)…"
    );
    assert_eq!(said.0[1], "Creating the propel distro (WSL 2, Ubuntu 24.04)…");
    assert!(said.0[2].starts_with("Installing propel-engine b1 and its runtime in propel"));
    let rootfs = p.home().join(CACHE_DIR).join(ROOTFS_FILE);
    assert_eq!(std::fs::read(&rootfs).unwrap(), ROOTFS);
    let calls = p.wsl.calls();
    assert_eq!(calls[0], "--version");
    assert_eq!(calls[1], "--list --verbose");
    assert_eq!(
        calls[2],
        format!(
            "--import propel {} {} --version 2",
            p.b.distro_dir.display(),
            rootfs.display()
        )
    );
    assert!(p.b.distro_dir.is_dir());
    assert_eq!(calls[4], root_call(&wsl_conf_script()));
    assert_eq!(
        calls[5], "--terminate propel",
        "wsl.conf is read at the next start"
    );
    assert_eq!(p.wsl.st().wsl_conf, WSL_CONF);
    assert!(calls.contains(&root_call(INSTALL_SCRIPT)));
    assert_eq!(
        std::fs::read_to_string(p.home().join(TOKEN_FILE)).unwrap().trim(),
        p.wsl.guest_token()
    );
    assert_eq!(r.token, p.home().join(TOKEN_FILE));
    // Again: nothing changes, nothing is downloaded.
    p.wsl.st().calls.clear();
    let r = p.b.setup(SHAPE, false, &mut |m| panic!("{m}")).unwrap();
    assert_eq!((r.created, r.started, r.installed), (false, false, false));
    assert_eq!(
        p.wsl.calls(),
        [
            "--version",
            "--list --verbose",
            &root_call(&wsl_conf_script()),
            "--list --verbose"
        ]
    );
    assert_eq!(p.rootfs.gets.load(Ordering::SeqCst), 1);
    // --force reinstalls.
    let r = p.b.setup(SHAPE, true, &mut |_| {}).unwrap();
    assert!(r.installed);
}

#[test]
fn setup_starts_a_stopped_distro_and_reuses_the_cached_rootfs() {
    let p = Pc::running("b1").stopped();
    let r = p.b.setup(SHAPE, false, &mut |_| {}).unwrap();
    assert_eq!((r.created, r.started, r.installed), (false, true, false));
    assert_eq!(p.holders(), 1);
    // A distro unregistered by hand: imported again from the cache.
    let p = Pc::absent();
    let cache = p.home().join(CACHE_DIR).join(ROOTFS_FILE);
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, ROOTFS).unwrap();
    let mut said = Said::default();
    p.b.setup(SHAPE, false, &mut said.f()).unwrap();
    assert_eq!(p.rootfs.gets.load(Ordering::SeqCst), 0);
    assert!(!said.0[0].starts_with("Downloading"), "{:?}", said.0);
    // A corrupt cache is downloaded again.
    let p = Pc::absent();
    let cache = p.home().join(CACHE_DIR).join(ROOTFS_FILE);
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, b"truncated").unwrap();
    p.b.setup(SHAPE, false, &mut |_| {}).unwrap();
    assert_eq!(p.rootfs.gets.load(Ordering::SeqCst), 1);
}

#[test]
fn setup_refuses_without_wsl2_or_a_payload() {
    let p = Pc::absent();
    p.wsl.st().missing = true;
    let e = p.b.setup(SHAPE, false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    p.wsl.st().missing = false;
    p.wsl.st().version = None;
    let e = p.b.setup(SHAPE, false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("old inbox WSL"), "{e}");
    assert!(e.to_string().contains("wsl --install --no-distribution"), "{e}");
    p.wsl.st().version = Some("WSL version: 1.2.5.0\n".into());
    let e = p.b.setup(SHAPE, false, &mut |_| {}).unwrap_err();
    assert!(
        e.to_string().contains("too old") && e.to_string().contains("wsl --update"),
        "{e}"
    );
    p.wsl.st().version = Some("\u{feff}WSL-Version: 2.0.14.0\n".into());
    assert_eq!(p.b.check_wsl().unwrap(), "\u{feff}WSL-Version: 2.0.14.0");
    let mut p = Pc::absent();
    p.b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let e = p.b.setup(SHAPE, false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(p.wsl.calls().is_empty(), "refused before anything");
    // A rootfs that doesn't match its pin.
    let mut p = Pc::absent();
    p.b.rootfs.sha256 = Sha256Hex::of(b"other").to_string();
    let e = p.b.setup(SHAPE, false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DownloadFailed);
    assert!(!p.wsl.calls().iter().any(|c| c.starts_with("--import")));
    p.b.rootfs.sha256 = "not hex".into();
    assert_eq!(p.b.rootfs(&mut |_| {}).unwrap_err().code(), ErrorCode::Internal);
}

#[test]
fn setup_fails_when_the_import_does() {
    let p = Pc::absent();
    p.wsl
        .st()
        .fail
        .push(("--import", PropelError::Internal("the disk is full".into())));
    let e = p.b.setup(SHAPE, false, &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("the disk is full"), "{e}");
}

// ---- the CLI through the bridge ----

#[test]
fn daemon_commands_go_through_the_bridge_over_tcp() {
    let p = Pc::running("b1");
    let r = p.run(&["ls", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json(), serde_json::json!([]));
    // `ls`, `kill` and `ping` never wake a stopped distro.
    let p = Pc::running("b1").stopped();
    let r = p.run(&["ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "No instances. propel-engine spawn restores one.\n");
    assert_eq!(p.holders(), 0);
    let r = p.run(&["kill", "inst-1"]);
    assert_eq!(r.code, 5, "{}", r.err);
    assert!(
        r.err.contains("propel is asleep, so no instance runs"),
        "{}",
        r.err
    );
    assert_eq!(p.holders(), 0);
    let r = p.run(&["ping", "inst-1"]);
    assert_ne!(r.code, 0);
    assert_eq!(p.holders(), 0);
    // What starts instances starts it.
    let r = p.run(&["snapshots", "ls", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(p.holders(), 1);
}

#[test]
fn vm_status_shows_the_distro_and_the_backend() {
    let p = Pc::running("b1");
    let r = p.run(&["vm", "status", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["name"], "propel");
    assert_eq!(v["status"], "running");
    assert_eq!(v["distro_dir"], p.b.distro_dir.to_str().unwrap());
    assert_eq!(v["api"], format!("http://{}", p.b.api));
    assert_eq!(v["daemon"]["backend"], "firecracker");
    assert_eq!(v.get("cpus"), None, "WSL2 sizes its VM");
    assert_eq!(v.get("socket"), None);
    let r = p.run(&["vm", "status"]);
    assert!(r.out.starts_with("propel  running"), "{}", r.out);
    assert!(r.out.contains("backend"), "{}", r.out);
    let p = Pc::absent();
    let r = p.run(&["vm", "status", "--json"]);
    assert_eq!(r.json()["status"], "absent");
}

#[test]
fn vm_start_stop_and_shell() {
    let p = Pc::running("b1").stopped();
    let r = p.run(&["vm", "start"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(p.holders(), 1);
    let r = p.run(&["vm", "stop"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(p.wsl.calls().contains(&"--terminate propel".to_owned()));
    assert!(!p.wsl.st().running);
    let p = Pc::running("b1");
    let r = p.run(&["vm", "shell"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let r = p.run(&["vm", "shell", "--", "uname", "-a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let calls = p.wsl.calls();
    assert!(
        calls.contains(&"attach -d propel -u root --cd /".to_owned()),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"attach -d propel -u root --cd / --exec uname -a".to_owned()),
        "{calls:?}"
    );
    p.wsl.st().attach_status = 3;
    let r = p.run(&["vm", "shell"]);
    assert_eq!((r.code, r.err.as_str()), (3, ""));
}

#[test]
fn vm_destroy_unregisters_and_cleans_up() {
    let p = Pc::running("b1");
    // What `--unregister` leaves: the directory, empty.
    std::fs::create_dir_all(&p.b.distro_dir).unwrap();
    let r = p.run(&["vm", "destroy", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "Deleted propel. `propel-engine setup` creates it again.\n");
    assert!(p.wsl.calls().contains(&"--unregister propel".to_owned()));
    assert!(!p.b.distro_dir.exists());
    assert!(!p.home().join(TOKEN_FILE).exists());
    assert_eq!(
        p.run(&["vm", "destroy", "--force"]).out,
        "propel doesn't exist; nothing to delete.\n"
    );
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
fn vm_config_sets_the_idle_timeout_and_refuses_a_shape() {
    let p = Pc::running("b1");
    let r = p.run(&["vm", "config", "--cpus", "4"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(
        r.err.contains(".wslconfig") && r.err.contains("wsl --shutdown"),
        "{}",
        r.err
    );
    let r = p.run(&["vm", "config", "--idle-timeout", "15m"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.err.contains("Setting propel to stop after 15m unused"),
        "WSL stops the distro, nothing powers off: {}",
        r.err
    );
    let t = IdleTimeout::After(HumanDuration::from_secs(15 * 60));
    let calls = p.wsl.calls();
    let i = calls
        .iter()
        .position(|c| *c == root_call(&idle_script(t)))
        .unwrap();
    assert_eq!(
        calls[i + 1],
        format!("spawn {}", root_call(HOLD_SCRIPT)),
        "held again"
    );
}

#[test]
fn doctor_and_setup_on_windows() {
    let mut p = Pc::running("b1");
    p.probe = Some(win_facts("26100", Some("WSL version: 2.3.26.0")));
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
    let r = p.run(&["doctor"]);
    assert!(r.out.contains("Windows x64"), "{}", r.out);
    assert!(r.out.contains("Ready: this PC can run Propel"), "{}", r.out);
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
    // No WSL: the distro's rows wait for it.
    p.probe = Some(win_facts("26100", None));
    let r = p.run(&["doctor", "--json"]);
    assert_ne!(r.code, 0);
    // Setup through the CLI.
    let mut p = Pc::absent();
    p.probe = Some(win_facts("26100", Some("WSL version: 2.3.26.0")));
    let r = p.run(&["setup", "--backend", "hvf"]);
    assert_eq!(r.code, 8, "{}", r.err);
    assert!(
        r.err.contains("needs macOS") && p.wsl.calls().is_empty(),
        "{}",
        r.err
    );
    let r = p.run(&["setup", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["platform"], "windows");
    let r = p.run(&["setup"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("Windows x64"), "{}", r.out);
    // An old Windows never reaches wsl.exe.
    let mut p = Pc::absent();
    p.probe = Some(win_facts("17763", Some("WSL version: 2.3.26.0")));
    let r = p.run(&["setup"]);
    assert_eq!(r.code, 8, "{}", r.err);
    assert!(p.wsl.calls().is_empty());
}

#[test]
fn capacity_errors_get_the_wslconfig_hint() {
    let p = Pc::running("b1");
    p.wsl.fake.state().fail.insert(
        "spawn",
        PropelError::CapacityExhausted {
            unit: "MiB".into(),
            resource: "memory".into(),
            need: 1,
            available: 0,
            retry_after_s: 5,
        },
    );
    let r = p.run(&["spawn"]);
    assert_ne!(r.code, 0);
    assert!(r.err.contains(".wslconfig"), "{}", r.err);
}

// ---- the real wsl.exe ----

#[test]
fn a_missing_wsl_exe_is_env_unsupported_with_the_install_command() {
    let w = RealWslctl {
        program: PathBuf::from("propel-test-no-such-wsl.exe"),
    };
    for e in [
        w.run(&["--version"], None).unwrap_err(),
        w.run_within(&["--version"], Duration::from_secs(1)).unwrap_err(),
        w.attach(&["--version"]).unwrap_err(),
        w.spawn(&["--version"]).unwrap_err(),
    ] {
        assert_eq!(e.code(), ErrorCode::EnvUnsupported);
        assert!(e.to_string().contains("wsl --install --no-distribution"), "{e}");
    }
    // System32's, by full path, on Windows; the bare name elsewhere (no SystemRoot).
    let program = RealWslctl::default().program;
    assert_eq!(program, propel_core::windows::system_exe("wsl.exe"));
    assert_eq!(program.is_absolute(), cfg!(windows), "{program:?}");
}

/// A stub `wsl.exe` (a shell script) for the real runner's plumbing.
#[cfg(unix)]
fn stub(dir: &Path, body: &str) -> RealWslctl {
    let p = dir.join("wsl.exe");
    crate::testkit::write_exe(&p, &format!("#!/bin/sh\n{body}\n"));
    RealWslctl { program: p }
}

#[cfg(unix)]
#[test]
fn the_real_runner_pipes_decodes_and_bounds() {
    let d = tempfile::tempdir().unwrap();
    // Input on stdin, UTF-8 out (WSL_UTF8 is set).
    let w = stub(d.path(), "echo \"utf8=$WSL_UTF8 args=$*\"; cat");
    assert_eq!(
        w.run(&["-d", "propel"], Some(b"piped")).unwrap(),
        "utf8=1 args=-d propel\npiped"
    );
    let big = vec![b'x'; 1 << 20];
    assert_eq!(
        w.run(&[], Some(&big)).unwrap().len(),
        "utf8=1 args=\n".len() + big.len()
    );
    // UTF-16LE (an older wsl.exe) is decoded too.
    let w = stub(d.path(), "printf 'N\\000a\\000m\\000e\\000\\r\\000\\n\\000'");
    assert_eq!(w.run(&[], None).unwrap(), "Name\r\n");
    // A failure carries the output's tail (wsl.exe writes its errors to stdout).
    let w = stub(
        d.path(),
        "echo 'There is no distribution with the supplied name.'; exit 1",
    );
    let e = w.run(&["-d", "nope"], None).unwrap_err();
    assert!(e.to_string().contains("`wsl.exe -d nope` failed"), "{e}");
    assert!(e.to_string().contains("There is no distribution"), "{e}");
    let e = w.run_within(&["-d", "nope"], Duration::from_secs(5)).unwrap_err();
    assert!(e.to_string().contains("There is no distribution"), "{e}");
    // Bounded: a stalled session is killed.
    let w = stub(d.path(), "sleep 5");
    let t = Instant::now();
    let e = w
        .run_within(&["-d", "propel"], Duration::from_millis(200))
        .unwrap_err();
    assert!(e.to_string().contains("gave no answer within"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(4));
    let w = stub(d.path(), "echo ok");
    assert_eq!(w.run_within(&[], Duration::from_secs(5)).unwrap(), "ok\n");
    // Attach reports the status; spawn returns at once.
    let w = stub(d.path(), "exit 7");
    assert_eq!(w.attach(&[]).unwrap(), 7);
    let w = stub(
        d.path(),
        &format!("sleep 1; touch {}", d.path().join("held").display()),
    );
    let t = Instant::now();
    w.spawn(&[]).unwrap();
    assert!(t.elapsed() < Duration::from_millis(900), "detached");
    // A stdin the program never reads is not an error it can't recover from.
    let w = stub(d.path(), "exit 0");
    let _ = w.run(&[], Some(&big));
    // A wsl.exe that fails without reading its stdin (a distro that won't start): its own
    // message is the error, not the broken pipe.
    let w = stub(d.path(), "echo 'the distro failed to start: boom'; exit 1");
    let e = w.run(&["-d", "propel"], Some(&big)).unwrap_err();
    assert!(e.to_string().contains("boom"), "{e}");
}

/// On Windows `wsl.exe` runs in `%SystemRoot%` (an absolute, existing directory), else the
/// temp directory; elsewhere (the tests' stubs) in `/`.
#[test]
fn wsl_exe_runs_in_a_fixed_directory() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(windows_cwd(Some(d.path().as_os_str())), d.path());
    let tmp = std::env::temp_dir();
    assert_eq!(windows_cwd(None), tmp);
    assert_eq!(
        windows_cwd(Some(std::ffi::OsStr::new("Windows"))),
        tmp,
        "relative"
    );
    let gone = d.path().join("no-such-windows");
    assert_eq!(windows_cwd(Some(gone.as_os_str())), tmp, "missing");
    let file = d.path().join("a-file");
    std::fs::write(&file, "").unwrap();
    assert_eq!(windows_cwd(Some(file.as_os_str())), tmp, "not a directory");

    let cwd = fixed_cwd();
    assert!(cwd.is_absolute() && cwd.is_dir(), "{cwd:?}");
    if !cfg!(windows) {
        assert_eq!(cwd, Path::new("/"));
    }
    // Every command the runner builds names it: `command` (run, run_within, spawn) and `base`
    // (attach). On Unix a real process shows it too (below).
    let w = RealWslctl {
        program: PathBuf::from("propel-test-no-such-wsl.exe"),
    };
    assert_eq!(w.command(&["--version"]).get_current_dir(), Some(cwd.as_path()));
    assert_eq!(w.base().get_current_dir(), Some(cwd.as_path()));
    // In the distro, scripts run in its `/`, not the Windows directory under `/mnt`.
    assert_eq!(
        WslBridge::root("true"),
        [
            "-d", "propel", "-u", "root", "--cd", "/", "--exec", "sh", "-c", "true"
        ]
    );
}

/// The real runner's `run`, `run_within`, `attach` and `spawn` all start `wsl.exe` in `/`
/// here, never the caller's directory; scripts in the distro run in its `/` as well.
#[cfg(unix)]
#[test]
fn the_real_runner_never_inherits_the_callers_directory() {
    let d = tempfile::tempdir().unwrap();
    assert_ne!(std::env::current_dir().unwrap(), Path::new("/"));
    // It reads its input first: a stub that exits before the writer thread wrote it fails the
    // run with a broken pipe.
    let w = stub(d.path(), "cat >/dev/null; pwd");
    assert_eq!(w.run(&[], None).unwrap(), "/\n");
    assert_eq!(w.run(&[], Some(b"in")).unwrap(), "/\n");
    assert_eq!(w.run_within(&[], Duration::from_secs(30)).unwrap(), "/\n");
    let w = stub(d.path(), "[ \"$(pwd)\" = / ] || exit 9");
    assert_eq!(w.attach(&[]).unwrap(), 0);
    let seen = d.path().join("spawned-in");
    let w = stub(d.path(), &format!("pwd > {}.tmp; mv {0}.tmp {0}", seen.display()));
    w.spawn(&[]).unwrap();
    let t = Instant::now();
    while !seen.exists() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "the spawned stub never ran"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "/\n");
}

#[test]
fn the_real_bridge_reaches_7171_with_the_mirrored_token() {
    let d = tempfile::tempdir().unwrap();
    let b = WslBridge::real(d.path(), "b1");
    assert_eq!(b.api, crate::ctx::WSL_API);
    assert_eq!(b.distro_dir, d.path().join("wsl"));
    assert_eq!(b.rootfs, RootfsPin::pinned());
    assert_eq!(b.host(), "http://127.0.0.1:7171");
    assert!(matches!(b.endpoint(), Target::Tcp { token: None, .. }));
    std::fs::write(d.path().join(TOKEN_FILE), "t0k\n").unwrap();
    match b.endpoint() {
        Target::Tcp { addr, token } => {
            assert_eq!((addr.as_str(), token.as_deref()), ("127.0.0.1:7171", Some("t0k")))
        }
        Target::Unix(_) => unreachable!(),
    }
    assert_eq!(
        (b.name(), b.kind(), b.tool(), b.arch()),
        ("propel", "WSL distro", "WSL", "linux-x86_64")
    );
    assert_eq!(b.memory_hint(), WSL_MEMORY_HINT);
    assert!(format!("{b:?}").contains("WslBridge"));
    assert_eq!(b.local_files(), [d.path().join(TOKEN_FILE)]);
    // The pin is a well-formed sha256 of a known size.
    assert!(ROOTFS_SHA256.parse::<Sha256Hex>().is_ok());
    assert!(ROOTFS_URL.starts_with("https://cloud-images.ubuntu.com/wsl/releases/24.04/"));
    assert!(ROOTFS_URL.ends_with(ROOTFS_FILE));
}

/// `connect --no-start` changes nothing on the distro: no session (so no start, no upgrade, no
/// token mirrored), whatever it finds.
#[test]
fn probe_is_side_effect_free() {
    let p = Pc::running("old");
    let h = p.b.probe().unwrap().expect("it answers");
    assert_eq!(h.build_id, "old", "reported as it is, never upgraded");
    // A stale token is the error that says how to mirror it again, never mirrored here.
    std::fs::write(p.b.token_path(), "stale\n").unwrap();
    let e = p.b.probe().unwrap_err();
    assert_eq!(e.code(), ErrorCode::Unauthorized);
    assert!(e.to_string().contains("without --no-start"), "{e}");
    assert_eq!(std::fs::read_to_string(p.b.token_path()).unwrap(), "stale\n");
    // A stopped distro is not running; no distro is not set up.
    let p = Pc::running("b1").stopped();
    assert_eq!(p.b.probe().unwrap(), None);
    let e = Pc::absent().b.probe().unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert_eq!(p.wsl.sessions(), 0, "{:?}", p.wsl.calls());
    assert!(!p.b.lock_path().exists(), "no lock taken");
}
