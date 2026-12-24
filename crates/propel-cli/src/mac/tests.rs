//! The daemon on the Mac itself: what a command does about the one that runs. The setup, doctor and
//! uninstall around it are in `host`'s tests.

use super::*;
use propel_core::daemon::Backend as _;

fn health(build: &str, api: u32, instances: u32) -> Health {
    let mut h = propel_core::daemon::fake::FakeBackend::new().health();
    h.build_id = build.into();
    h.api = api;
    h.instances = instances;
    h.busy = Some(instances > 0);
    h
}

#[test]
fn a_daemon_of_another_build_is_replaced_when_idle_and_drained_when_busy() {
    use Policy::{Lenient, Strict};
    let api = propel_proto::API_VERSION;
    let d = tempfile::tempdir().unwrap();
    let ctx = Ctx::for_tests(d.path());
    let cases = [
        (health(BUILD, api, 3), Strict, Verdict::Current),
        (health(BUILD, api, 0), Strict, Verdict::Current),
        (health("old", api, 0), Strict, Verdict::Replace),
        (health("old", api, 0), Lenient, Verdict::Replace),
        (health("old", api, 1), Lenient, Verdict::Drain),
        (health("old", api, 1), Strict, Verdict::Refuse),
        (health(BUILD, api + 1, 1), Lenient, Verdict::Refuse),
    ];
    for (h, policy, want) in &cases {
        assert_eq!(verdict(&ctx, h, *policy), *want, "{h:?} {policy:?}");
    }
    // The assets were replaced since it started.
    install_as(&ctx, "0.0.0");
    assert_eq!(verdict(&ctx, &cases[0].0, Strict), Verdict::Current, "busy");
    assert_eq!(verdict(&ctx, &cases[1].0, Strict), Verdict::Replace);
}

/// What `version` of Propel left as its installed assets, whose files are gone.
fn install_as(ctx: &Ctx, version: &str) -> InstalledAssets {
    use propel_core::assets::{ProviderKind, installed::InstalledFile};
    let file = |name: &str| InstalledFile {
        path: ctx.propel_home.join(name),
        sha256: propel_core::digest::Sha256Hex([0; 32]),
        bytes: 1,
    };
    let i = InstalledAssets {
        schema: propel_core::assets::installed::INSTALLED_SCHEMA.into(),
        provider: ProviderKind::LocalBuild,
        arch: Arch::Aarch64,
        assets_hash: format!("sha256:{}", "cd".repeat(32)).parse().unwrap(),
        propel_version: version.into(),
        inputs: serde_json::json!({}),
        backend: BackendId::Hvf,
        firecracker: None,
        kernel: Some(file("kernel")),
        runsc: None,
        e2fsprogs: None,
        rootfs: file("rootfs"),
    };
    std::fs::create_dir_all(AssetStore::new(&ctx.propel_home).runtime).unwrap();
    i.write(&AssetStore::new(&ctx.propel_home)).unwrap();
    i
}

#[test]
fn only_an_install_on_a_mac_is_one() {
    let d = tempfile::tempdir().unwrap();
    assert!(!installed(d.path()));
    let lock = AssetStore::new(d.path()).installed_lock_for(BackendId::Hvf);
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, b"{}").unwrap();
    assert_eq!(installed(d.path()), cfg!(target_os = "macos"));
}

/// What removes the VM of earlier versions touches nothing else, whatever the home is called.
#[test]
fn the_vm_of_earlier_versions_is_told_by_its_directory() {
    let d = tempfile::tempdir().unwrap();
    for (name, quoted) in [("home", false), ("my home", true), ("it's", true)] {
        let home = d.path().join(name);
        assert_eq!(OldVm::find(&home), None);
        let vm = home.join("lima/propel-vm");
        std::fs::create_dir_all(&vm).unwrap();
        let old = OldVm::find(&home).unwrap();
        assert_eq!(old.path, vm);
        assert_eq!(old.remove.contains('\''), quoted, "{}", old.remove);
        for f in ["bin/propel-linux-aarch64", "bin/propel", "volumes/v"] {
            let p = home.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        // `limactl` records what it was asked, and for which home.
        let sh = format!(
            "limactl() {{ printf '%s\\n' \"$LIMA_HOME\" \"$*\"; }}; {}",
            old.remove
        );
        let out = std::process::Command::new("sh")
            .args(["-c", &sh])
            .output()
            .unwrap();
        assert!(out.status.success(), "{sh}: {out:?}");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("{}\ndelete --force propel-vm\n", home.join("lima").display())
        );
        assert!(!home.join("lima").exists() && !home.join("bin/propel-linux-aarch64").exists());
        assert!(home.join("bin/propel").exists() && home.join("volumes/v").exists());
        assert_eq!(OldVm::find(&home), None);
    }
}

#[test]
fn a_mac_has_one_backend() {
    use crate::cli::BackendArg;
    assert!(has_backend(BackendArg::Auto).is_ok() && has_backend(BackendArg::Hvf).is_ok());
    for b in [BackendArg::Firecracker, BackendArg::Gvisor] {
        let e = has_backend(b).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
        assert!(e.to_string().contains("leave --backend out"), "{e}");
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use crate::testkit::Daemon;
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    use crate::ctx::Platform;

    fn ctx(dir: &Path) -> Ctx {
        let ctx = Ctx {
            platform: Platform::Mac,
            ..Ctx::for_tests(dir)
        };
        crate::testkit::set_up(&ctx.propel_home);
        ctx
    }

    /// A process that holds the locks and listens as the daemon of `ctx` does, answers every
    /// request with `h` and, `deaf`, heeds no request to end; in use, only that which asks nothing.
    fn stand_in(ctx: &Ctx, h: &Health, heeds: &str) -> Child {
        ctx.store().make_dirs().unwrap();
        let sock = ctx.run_dir.join("propel.sock");
        let _ = std::fs::remove_file(&sock);
        let child = Command::new("python3")
            .args(["-c", STAND_IN, &sock.display().to_string()])
            .args([&ctx.propel_home, &ctx.run_dir].map(|d| d.join("daemon.lock")))
            .args([serde_json::to_string(h).unwrap().as_str(), heeds])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let t = Instant::now();
        while listener(&sock).is_none() {
            assert!(t.elapsed() < Duration::from_secs(20), "it never listened");
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    }
    const STAND_IN: &str = r#"
import fcntl, signal, socket, sys
signal.alarm(60)
_, sock, home, run, body, heeds = sys.argv
if heeds != 'all': signal.signal(signal.SIGUSR1, signal.SIG_IGN)
if heeds == 'nothing': signal.signal(signal.SIGTERM, signal.SIG_IGN)
locks = [open(p, 'w') for p in (home, run)]
for l in locks: fcntl.flock(l, fcntl.LOCK_EX)
s = socket.socket(socket.AF_UNIX); s.bind(sock); s.listen(8)
body = body.encode()
while True:
    c, _ = s.accept()
    if c.recv(65536):
        c.sendall(b'HTTP/1.1 200 OK\r\nPropel-Api: 1\r\nContent-Length: %d\r\n\r\n' % len(body) + body)
    c.close()
"#;

    /// Reaps `c` as it ends: a zombie still counts as running.
    fn reaped(mut c: Child) -> std::thread::JoinHandle<std::process::ExitStatus> {
        std::thread::spawn(move || c.wait().unwrap())
    }

    fn told(ctx: &Ctx, policy: Policy) -> (Result<Client>, Vec<String>) {
        let mut said = Vec::new();
        let r = connect(ctx, policy, &mut |m| said.push(m.to_owned()));
        (r, said)
    }

    #[test]
    fn an_idle_daemon_of_another_build_is_ended_before_a_command_goes_on() {
        let d = crate::testkit::short_dir();
        let ctx = ctx(d.path());
        assert!(told(&ctx, Policy::Strict).0.is_ok(), "none runs");
        let old = reaped(stand_in(
            &ctx,
            &health("old", propel_proto::API_VERSION + 1, 0),
            "all",
        ));
        let (c, said) = told(&ctx, Policy::Strict);
        assert_eq!(
            said,
            [format!("Replacing the propel daemon (build old → {BUILD})…")]
        );
        assert!(old.is_finished() || !c.unwrap().listening().unwrap());
        old.join().unwrap();
        assert!(awake(&ctx).unwrap().is_none());
        // `setup` does the same to one without the assets it has just installed.
        let api = propel_proto::API_VERSION;
        let mut h = health(BUILD, api, 0);
        let same = reaped(stand_in(&ctx, &h, "all"));
        assert_eq!(refresh(&ctx).unwrap(), "running");
        let now = install_as(&ctx, "0.0.0").assets_hash.to_string();
        assert_eq!(refresh(&ctx).unwrap(), "replaced: starts with the next command");
        same.join().unwrap();
        assert_eq!(refresh(&ctx).unwrap(), "starts with the next command");
        // One that has them, and one that hasn't but is in use, as it alone knows.
        h.assets.assets_hash = now;
        let has = stand_in(&ctx, &h, "force");
        assert_eq!(refresh(&ctx).unwrap(), "running");
        end(&ctx, has);
        for (build, served) in [(BUILD, true), ("old", false)] {
            let used = stand_in(&ctx, &health(build, api, 0), "force");
            assert_eq!(
                refresh(&ctx).unwrap(),
                "busy (it answers another command), so it stays as it is until it is idle"
            );
            let (c, said) = told(&ctx, Policy::Strict);
            assert_eq!((c.is_ok(), said.len()), (served, 1), "{said:?}");
            if let Err(e) = c {
                assert!(e.to_string().contains(IN_USE), "{e}");
            }
            end(&ctx, used);
        }
    }

    /// Ends a stand-in, whatever it heeds.
    fn end(ctx: &Ctx, c: Child) {
        let c = reaped(c);
        drop(
            stop_within(ctx, true, Duration::from_millis(500))
                .unwrap()
                .unwrap(),
        );
        c.join().unwrap();
    }

    /// After an upgrade the first command installs what its servers need, before it starts a daemon.
    #[test]
    fn a_command_brings_the_runtime_assets_up_to_its_build() {
        let d = crate::testkit::short_dir();
        let provider = crate::testkit::FakeProvider::default();
        let ctx = Ctx {
            payload: crate::testkit::payload,
            provider: Some(Box::new(provider.clone())),
            ..ctx(d.path())
        };
        let installs = || provider.0.load(std::sync::atomic::Ordering::SeqCst);
        install_as(&ctx, "0.0.0");
        let (c, said) = told(&ctx, Policy::Lenient);
        assert!(c.is_ok());
        assert_eq!(
            said,
            [
                format!("Installing runtime assets for build {BUILD}…"),
                "Downloading the fakes".into()
            ]
        );
        let (_, said) = told(&ctx, Policy::Strict);
        assert!(installs() == 1 && said.is_empty(), "{said:?}");
        // Those of another lock that this build installed are what somebody asked for, unless they are
        // damaged. (Its own guest is in them.)
        let store = AssetStore::new(&ctx.propel_home);
        let mut own = InstalledAssets::read_for(&store, BackendId::Hvf).unwrap();
        let rootfs = own.rootfs.path.clone();
        own.assets_hash = format!("sha256:{}", "ee".repeat(32)).parse().unwrap();
        own.write(&store).unwrap();
        told(&ctx, Policy::Strict).0.unwrap();
        assert_eq!(installs(), 1);
        own.propel_version = "0.0.0".into();
        own.write(&store).unwrap();
        told(&ctx, Policy::Strict).0.unwrap();
        assert_eq!(installs(), 2);
        std::fs::remove_file(rootfs).unwrap();
        told(&ctx, Policy::Strict).0.unwrap();
        assert_eq!(installs(), 3);
    }

    /// An older home, set up when a Mac needed Homebrew's e2fsprogs, and one that had to do without.
    #[test]
    fn a_command_brings_an_older_home_its_e2fsprogs() {
        let d = crate::testkit::short_dir();
        let provider = crate::testkit::FakeProvider::default();
        let ctx = Ctx {
            payload: crate::testkit::payload,
            provider: Some(Box::new(provider.clone())),
            ..ctx(d.path())
        };
        let installs = || provider.0.load(std::sync::atomic::Ordering::SeqCst);
        let store = AssetStore::new(&ctx.propel_home);
        install_as(&ctx, "0.0.0");
        told(&ctx, Policy::Strict).0.unwrap();
        let whole = InstalledAssets::read_for(&store, BackendId::Hvf).unwrap();
        let program = whole.e2fsprogs.clone().unwrap().programs.remove(0).path;
        assert_eq!(installs(), 1);
        // All but the e2fsprogs is this build's.
        std::fs::remove_dir_all(store.runtime.join("e2fsprogs")).unwrap();
        let mut old = whole.clone();
        old.e2fsprogs = None;
        old.write(&store).unwrap();
        told(&ctx, Policy::Strict).0.unwrap();
        assert!(installs() == 2 && program.is_file());
        assert_eq!(InstalledAssets::read_for(&store, BackendId::Hvf).unwrap(), whole);
        // They couldn't be had: left at that by this version, tried again by the next.
        let mut without = whole.clone();
        let e = without.e2fsprogs.as_mut().unwrap();
        (e.programs, e.missing) = (Vec::new(), Some("HTTP 404".into()));
        without.write(&store).unwrap();
        told(&ctx, Policy::Strict).0.unwrap();
        assert_eq!(installs(), 2);
        without.propel_version = "0.0.0".into();
        without.write(&store).unwrap();
        told(&ctx, Policy::Strict).0.unwrap();
        assert_eq!(installs(), 3);
        assert_eq!(InstalledAssets::read_for(&store, BackendId::Hvf).unwrap(), whole);
    }

    #[test]
    fn a_run_directory_serves_one_home() {
        let d = crate::testkit::short_dir();
        let ours = ctx(d.path());
        let theirs = Ctx {
            propel_home: d.path().join("other"),
            ..ctx(d.path())
        };
        let mut held = theirs.store().claim(Duration::ZERO).unwrap();
        held.sign(&propel_core::store::Daemon::new(
            1,
            &theirs.propel_home,
            &socket(&theirs),
        ));
        assert!(usable(&theirs).is_ok());
        let e = told(&ours, Policy::Strict).0.unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
        assert!(e.to_string().contains("PROPEL_RUN_DIR"), "{e}");
        assert!(remove(&ours, true, true, &|| Ok(())).is_err());
        assert!(ours.run_dir.join("daemon.lock").exists());
    }

    #[test]
    fn a_daemon_that_ends_as_it_is_asked_is_none_or_the_one_after_it() {
        use std::io::{Read as _, Write as _};
        let d = crate::testkit::short_dir();
        let ctx = ctx(d.path());
        std::fs::create_dir_all(&ctx.run_dir).unwrap();
        let l = std::os::unix::net::UnixListener::bind(socket(&ctx)).unwrap();
        let body = serde_json::to_string(&health(BUILD, propel_proto::API_VERSION, 0)).unwrap();
        let asked = std::thread::spawn(move || {
            // Cut off, twice, then left waiting; the next one answers, and ends as well.
            let (mut cut, mut waiting) = (0, Vec::new());
            for c in l.incoming() {
                let mut c = c.unwrap();
                let mut head = [0; 4096];
                if c.read(&mut head).unwrap() > 0 {
                    cut += 1;
                    if cut == 3 {
                        waiting.push(c);
                    } else if cut > 3 {
                        write!(
                            c,
                            "HTTP/1.1 200 OK\r\nPropel-Api: 1\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .unwrap();
                        return;
                    }
                }
            }
        });
        assert_eq!(awake(&ctx).unwrap().unwrap().0.build_id, BUILD);
        asked.join().unwrap();
        assert!(awake(&ctx).unwrap().is_none());
    }

    #[test]
    fn a_busy_daemon_of_another_build_only_serves_what_drains_it() {
        let d = Daemon::start();
        let ctx = Ctx {
            platform: Platform::Mac,
            ..d.ctx()
        };
        crate::testkit::set_up(&ctx.propel_home);
        d.fake.state().build_id = Some(BUILD.into());
        d.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
        let (c, said) = told(&ctx, Policy::Strict);
        assert!(c.is_ok() && said.is_empty(), "{said:?}");
        d.fake.state().build_id = Some("old".into());
        let (c, said) = told(&ctx, Policy::Lenient);
        assert!(
            c.is_ok() && said[0].contains("replaced once it is idle"),
            "{said:?}"
        );
        let e = told(&ctx, Policy::Strict).0.unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::VersionMismatch);
        assert!(e.to_string().contains("propel-engine kill --all"), "{e}");
        assert!(refresh(&ctx).unwrap().starts_with("busy (1 instance(s)"));
        // `connect` says the same, and what only asks reports the daemon as it is.
        let run = |args: &[&str]| {
            crate::testkit::run_ctx(
                || {
                    Ok(Ctx {
                        platform: Platform::Mac,
                        ..d.ctx()
                    })
                },
                args,
            )
        };
        assert_eq!(run(&["connect"]).code, 3);
        let r = run(&["--json", "connect", "--no-start"]);
        assert_eq!((r.code, &r.json()["engine"]["build_id"]), (0, &"old".into()));
        assert_eq!(run(&["ls"]).code, 0);
    }

    #[test]
    fn a_daemon_that_heeds_nothing_is_killed_only_by_force() {
        let d = crate::testkit::short_dir();
        let ctx = ctx(d.path());
        let quick = Duration::from_millis(200);
        let none_runs = stop_within(&ctx, false, quick).unwrap().unwrap();
        // Another that listens no more but still saves its worlds isn't gone.
        let e = stop_within(&ctx, true, quick).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
        assert!(e.to_string().contains("still saves its worlds"), "{e}");
        assert!(remove_within(&ctx, quick, true, true, &|| Ok(())).is_err() && ctx.run_dir.exists());
        drop(none_runs);
        let deaf = reaped(stand_in(&ctx, &health(BUILD, 1, 0), "nothing"));
        assert!(stop(&ctx, false).unwrap().is_none(), "it is in use");
        assert!(!deaf.is_finished());
        drop(stop_within(&ctx, true, quick).unwrap().unwrap());
        deaf.join().unwrap();
        // One that is stuck as it ends listens no more, but its lock says who it is.
        let stuck = stand_in(&ctx, &health(BUILD, 1, 0), "nothing");
        let who = propel_core::store::Daemon::new(stuck.id(), &ctx.propel_home, &socket(&ctx));
        for dir in [&ctx.propel_home, &ctx.run_dir] {
            std::fs::write(dir.join("daemon.lock"), serde_json::to_string(&who).unwrap()).unwrap();
        }
        std::fs::remove_file(socket(&ctx)).unwrap();
        let r = doctor(&ctx, &propel_core::macos::MacFacts::default());
        let row = r.checks.iter().find(|c| c.id == "daemon").unwrap();
        assert!(row.status == Status::Warn && row.summary.contains(&format!("(pid {})", stuck.id())));
        let stuck = reaped(stuck);
        let e = stop_within(&ctx, false, quick).unwrap_err();
        assert!(e.to_string().contains("still saves its worlds"), "{e}");
        assert!(!stuck.is_finished());
        drop(stop_within(&ctx, true, quick).unwrap().unwrap());
        stuck.join().unwrap();
    }

    /// Whoever waited for an uninstall to be done doesn't set Propel up again, nor leave a trace.
    #[test]
    fn a_command_that_waited_for_an_uninstall_finds_nothing() {
        let d = crate::testkit::short_dir();
        let provider = crate::testkit::FakeProvider::default();
        let ctx = Ctx {
            payload: crate::testkit::payload,
            provider: Some(Box::new(provider.clone())),
            ..ctx(d.path())
        };
        // Its assets are an earlier build's, so that a command would replace them.
        install_as(&ctx, "0.0.0");
        std::thread::scope(|s| {
            let waited = std::cell::Cell::new(None);
            let done = remove_within(&ctx, STOP_WAIT, false, true, &|| {
                let ctx = || Ctx {
                    payload: crate::testkit::payload,
                    provider: Some(Box::new(provider.clone())),
                    platform: Platform::Mac,
                    ..Ctx::for_tests(d.path())
                };
                waited.set(Some((
                    s.spawn(move || told(&ctx(), Policy::Strict).0.map(drop)),
                    s.spawn(|| {
                        let store = Ctx::for_tests(d.path()).store();
                        crate::client::start_lock(&store, || set_up(&store)).map(drop)
                    }),
                )));
                std::thread::sleep(Duration::from_millis(200));
                Ok(())
            });
            done.unwrap();
            let (command, starts) = waited.take().unwrap();
            for r in [command.join().unwrap(), starts.join().unwrap()] {
                let e = r.unwrap_err();
                assert!(e.to_string().contains("isn't set up on this Mac"), "{e}");
            }
        });
        assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!ctx.run_dir.exists() && !AssetStore::new(&ctx.propel_home).runtime.exists());
    }
}
