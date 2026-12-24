//! The WSL2 bridge against a scripted `wsl.exe` ([`FakeWsl`]) whose `propel` distro runs a fake
//! daemon behind a loopback relay: every flow, on every platform the tests run on.

use super::guest::{HOLD_SCRIPT, INSTALL_SCRIPT, WSL_CONF, stage_script, wsl_conf_script};
use super::*;
use crate::client::Target;
use crate::testkit::{PAYLOAD, Pc, ROOTFS, utf16};
use propel_core::daemon::fake::instance;
use propel_core::windows::decode_output;
use std::sync::atomic::Ordering;

/// The bridge's status lines, collected.
#[derive(Default)]
struct Said(Vec<String>);
impl Said {
    fn f(&mut self) -> impl FnMut(&str) + '_ {
        |m| self.0.push(m.to_owned())
    }
}

fn root_call(script: &str) -> String {
    format!("-d propel -u root --cd / --exec sh -c {script}")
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
    let m = listed(&list("Running"), None);
    assert_eq!((m.state.as_str(), m.running, m.asleep), ("running", true, false));
    let m = listed(&list("Stopped"), None);
    assert_eq!((m.running, m.asleep), (false, true));
    let m = listed(&list("Installing"), None);
    assert_eq!((m.running, m.asleep), (false, false), "busy, not asleep");
    // German: `Wird ausgeführt` / `Beendet`; the running list decides.
    let names = vec!["propel".to_owned()];
    let m = listed(&list("Wird ausgeführt"), Some(&names));
    assert_eq!(
        (m.state.as_str(), m.running, m.asleep),
        ("running", true, false),
        "the status the doctor and `vm status` decide on, not the localized word"
    );
    let m = listed(&list("Beendet"), Some(&[]));
    assert_eq!((m.state.as_str(), m.running, m.asleep), ("stopped", false, true));
    assert!(known_state("STOPPED") && !known_state("Beendet"));
}

#[test]
fn distro_lists_the_distro_and_refuses_wsl1() {
    let p = Pc::absent();
    assert_eq!(
        p.b.distro().unwrap(),
        None,
        "`--list` fails with no distro at all"
    );
    p.wsl.st().other = true;
    assert_eq!(p.b.distro().unwrap(), None, "another distro only");
    let p = Pc::running("b1");
    let m = p.b.distro().unwrap().unwrap();
    assert_eq!((m.state.as_str(), m.running), ("running", true));
    assert_eq!(
        p.wsl.calls(),
        ["--list --verbose"],
        "an English state needs one call"
    );
    p.wsl.st().other = true;
    assert!(p.b.distro().unwrap().unwrap().running, "behind another distro");
    // A localized state: asked again, locale-free.
    p.wsl.st().state = Some("Wird ausgeführt");
    p.wsl.st().calls.clear();
    assert!(p.b.distro().unwrap().unwrap().running);
    assert_eq!(p.wsl.calls(), ["--list --verbose", "--list --running --quiet"]);
    p.wsl.st().wsl_version = 1;
    let e = p.b.distro().unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("wsl --set-version propel 2"), "{e}");
    // wsl.exe itself missing is not "not set up".
    p.wsl.st().missing = true;
    assert_eq!(p.b.distro().unwrap_err().code(), ErrorCode::EnvUnsupported);
    // Nor is a failing list while the distro's disk is there (WSL's service failed): that is
    // the error, never an invitation to import it again.
    let p = Pc::absent();
    p.wsl.st().fail.push((
        "--list --verbose",
        PropelError::Internal("Wsl/Service/E_UNEXPECTED".into()),
    ));
    assert_eq!(p.b.distro().unwrap(), None, "no disk: nothing set up");
    std::fs::create_dir_all(&p.b.distro_dir).unwrap();
    std::fs::write(p.b.distro_dir.join(DISK), b"").unwrap();
    let e = p.b.distro().unwrap_err();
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
    assert!(e.to_string().contains(&p.b.url()), "{e}");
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
    // A disk tier being written or a push still pending is work an upgrade would cut short.
    for (instances, builds, disk, pushes) in [(1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 2)] {
        {
            let mut f = p.wsl.fake.state();
            f.instances = (1..=instances).map(|n| instance(n, None, "snp")).collect();
            f.prepares_in_flight = builds;
            f.disk_tiers_pending = disk;
            f.pushes_pending = pushes;
        }
        let e = p.b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
        assert_eq!(e.code(), ErrorCode::VersionMismatch);
        let remedy = e.details().unwrap()["remedy"].as_str().unwrap().to_owned();
        assert!(remedy.contains("propel-engine vm upgrade --force"), "{remedy}");
        assert!(
            remedy.contains(&format!(
                "{instances} instance(s), {builds} build(s), {} background job(s)",
                disk + pushes
            )),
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
    }
    assert_eq!(p.wsl.sessions(), 0, "nothing installed");
}

#[test]
fn another_api_version_is_never_tolerated() {
    let mut p = Pc::running("b1");
    p.b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let mut h = p.b.health().unwrap();
    h.api += 1;
    let e = p.b.handshake(h, Policy::Lenient, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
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
            .contains("the embedded Linux propel-engine is of another build")
    );
}

// ---- concurrent commands ----

/// Four threads run `ensure` at once.
fn ensure_concurrently(p: &Pc) {
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                barrier.wait();
                assert_eq!(p.b.ensure(Policy::Strict, &mut |_| {}).unwrap().build_id, "b1");
            });
        }
    });
}

#[test]
fn concurrent_commands_upgrade_the_daemon_or_start_the_distro_once() {
    let p = Pc::running("old");
    ensure_concurrently(&p);
    let install = root_call(INSTALL_SCRIPT);
    let calls = p.wsl.calls();
    assert_eq!(calls.iter().filter(|c| **c == install).count(), 1, "{calls:?}");
    assert!(p.b.lock_path().is_file());
    let p = Pc::running("b1").stopped();
    ensure_concurrently(&p);
    assert_eq!(p.holders(), 1, "{:?}", p.wsl.calls());
}

#[test]
fn a_held_lock_holds_back_everything_but_a_current_daemon() {
    let p = Pc::running("b1");
    let held = p.b.lock().unwrap();
    // A current daemon needs no lock.
    p.b.ensure(Policy::Strict, &mut |_| {}).unwrap();
    // A daemon of another build waits for the holder (here: a command upgrading it).
    p.wsl.fake.state().build_id = Some("old".into());
    std::thread::scope(|s| {
        let t = s.spawn(|| p.b.ensure(Policy::Strict, &mut |_| {}).map(|h| h.build_id));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!t.is_finished());
        p.wsl.fake.state().build_id = Some("b1".into());
        drop(held);
        assert_eq!(t.join().unwrap().unwrap(), "b1");
    });
    assert_eq!(p.wsl.sessions(), 0, "the holder already upgraded it");
}

// ---- the token, and daemons that don't answer ----

#[test]
fn a_new_token_is_mirrored_on_401() {
    let p = Pc::running("b1");
    std::fs::write(p.home().join(TOKEN_FILE), "stale\n").unwrap();
    assert_eq!(p.b.health().unwrap().build_id, "b1");
    assert_eq!(
        std::fs::read_to_string(p.home().join(TOKEN_FILE)).unwrap().trim(),
        p.wsl.guest_token()
    );
    assert_eq!(p.wsl.calls(), [root_call(&format!("cat {}", guest::TOKEN))]);
    // An empty token in the distro is an error, never mirrored.
    let real = std::fs::read_to_string(&p.wsl.token).unwrap();
    std::fs::write(&p.wsl.token, " \n").unwrap();
    let e = p.b.mirror_token().unwrap_err();
    assert!(e.to_string().contains("api-token is empty"), "{e}");
    std::fs::write(&p.wsl.token, real).unwrap();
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

/// The distro was stopping when the command came: seen running, then gone while the command waits
/// for its daemon.
#[test]
fn a_distro_that_stops_while_a_command_waits_is_started_again() {
    let p = Pc::running("b1");
    p.wsl.halt();
    p.wsl.st().dead_starts = 1;
    let mut said = Said::default();
    std::thread::scope(|s| {
        s.spawn(|| {
            while p.holders() == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            p.wsl.st().running = false;
        });
        p.b.ensure(Policy::Strict, &mut said.f()).unwrap();
    });
    assert_eq!(said.0, ["Starting the propel daemon in propel…", STARTING]);
    assert_eq!(p.holders(), 2, "{:?}", p.wsl.calls());
}

/// Systemd is asked, says that nothing failed, and the wait goes on.
#[test]
fn a_slow_daemon_is_waited_for() {
    let mut p = Pc::running("b1");
    p.wsl.halt();
    p.wsl.st().dead_starts = 1;
    p.b.timing.diagnose = Duration::from_millis(50);
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            p.wsl.serve();
        });
        p.b.ensure(Policy::Strict, &mut |_| {}).unwrap();
    });
    let asked = root_call(guest::DIAGNOSE_SCRIPT);
    assert!(p.wsl.calls().contains(&asked), "{:?}", p.wsl.calls());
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
    let r = p.b.setup(false, &mut said.f()).unwrap();
    assert_eq!(
        (r.platform, r.created, r.started, r.installed, r.build_id.as_str()),
        ("windows", true, true, true, "b1")
    );
    assert_eq!(r.vm.status, "running");
    assert_eq!(r.vm.distro_dir, p.b.distro_dir);
    assert_eq!(r.vm.api, format!("http://{}", p.b.api));
    assert_eq!(r.vm.daemon.as_ref().unwrap().backend, "firecracker");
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
    let r = p.b.setup(false, &mut |m| panic!("{m}")).unwrap();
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
    let r = p.b.setup(true, &mut |_| {}).unwrap();
    assert!(r.installed);
}

#[test]
fn setup_starts_a_stopped_distro_and_reuses_the_cached_rootfs() {
    let p = Pc::running("b1").stopped();
    let r = p.b.setup(false, &mut |_| {}).unwrap();
    assert_eq!((r.created, r.started, r.installed), (false, true, false));
    assert_eq!(p.holders(), 1);
    // A distro unregistered by hand: imported again from the cache.
    let p = Pc::absent();
    let cache = p.home().join(CACHE_DIR).join(ROOTFS_FILE);
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, ROOTFS).unwrap();
    let mut said = Said::default();
    p.b.setup(false, &mut said.f()).unwrap();
    assert_eq!(p.rootfs.gets.load(Ordering::SeqCst), 0);
    assert!(!said.0[0].starts_with("Downloading"), "{:?}", said.0);
    // A corrupt cache is downloaded again.
    let p = Pc::absent();
    let cache = p.home().join(CACHE_DIR).join(ROOTFS_FILE);
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, b"truncated").unwrap();
    p.b.setup(false, &mut |_| {}).unwrap();
    assert_eq!(p.rootfs.gets.load(Ordering::SeqCst), 1);
}

#[test]
fn setup_refuses_without_wsl2_or_a_payload() {
    let p = Pc::absent();
    p.wsl.st().missing = true;
    let e = p.b.setup(false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    p.wsl.st().missing = false;
    p.wsl.st().version = None;
    let e = p.b.setup(false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("old inbox WSL"), "{e}");
    assert!(e.to_string().contains("wsl --install --no-distribution"), "{e}");
    p.wsl.st().version = Some("WSL version: 1.2.5.0\n".into());
    let e = p.b.setup(false, &mut |_| {}).unwrap_err();
    assert!(
        e.to_string().contains("too old") && e.to_string().contains("wsl --update"),
        "{e}"
    );
    p.wsl.st().version = Some("\u{feff}WSL-Version: 2.0.14.0\n".into());
    p.b.check_wsl().unwrap();
    let mut p = Pc::absent();
    p.b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let e = p.b.setup(false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(p.wsl.calls().is_empty(), "refused before anything");
    // A rootfs that doesn't match its pin.
    let mut p = Pc::absent();
    p.b.rootfs.sha256 = Sha256Hex::of(b"other").to_string();
    let e = p.b.setup(false, &mut |_| {}).unwrap_err();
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
    let e = p.b.setup(false, &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("the disk is full"), "{e}");
}

/// `wsl.exe` may say that all is well when it isn't: nothing is installed in a distro that isn't there.
#[test]
fn setup_fails_when_the_imported_distro_isnt_listed() {
    let p = Pc::absent();
    p.wsl.st().imports_nothing = true;
    let e = p.b.setup(false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(e.to_string().contains("propel isn't listed"), "{e}");
    let calls = p.wsl.calls();
    assert!(calls.last().unwrap().starts_with("--list"), "{calls:?}");
    // Once it is there, a second run goes on.
    p.wsl.st().imports_nothing = false;
    p.b.setup(false, &mut |_| {}).unwrap();
}

#[test]
fn the_real_bridge_reaches_7171_with_the_mirrored_token() {
    let d = tempfile::tempdir().unwrap();
    let b = WslBridge::real(d.path(), "b1");
    assert_eq!(b.distro_dir, d.path().join("wsl"));
    assert_eq!(b.rootfs, RootfsPin::pinned());
    assert_eq!(b.url(), "http://127.0.0.1:7171");
    assert!(matches!(b.client().target, Target::Tcp { token: None, .. }));
    std::fs::write(d.path().join(TOKEN_FILE), "t0k\n").unwrap();
    match b.client().target {
        Target::Tcp { addr, token } => {
            assert_eq!((addr.as_str(), token.as_deref()), ("127.0.0.1:7171", Some("t0k")))
        }
        Target::Unix(_) => unreachable!(),
    }
    assert!(format!("{b:?}").contains("WslBridge"));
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
