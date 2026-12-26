//! `propel-engine uninstall`: on Linux against a temp sysroot, a scripted systemd and the fake
//! daemon on its socket; on macOS against a temp home; on Windows against a fake `wsl.exe` (those run
//! on every host).

use crate::ctx::Ctx;
use crate::testkit::{Pc, Run, run_ctx};
use crate::wsl::ROOTFS_FILE;
use propel_core::Result;
use propel_proto::ErrorCode;
use serde_json::json;
use std::path::PathBuf;

fn uninstall(ctx: impl FnOnce() -> Result<Ctx>, args: &[&str]) -> Run {
    let mut a = vec!["uninstall"];
    a.extend_from_slice(args);
    run_ctx(ctx, &a)
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::testkit::{Daemon, Systemd};
    use propel_core::setup::{
        LIB_DIR, RUNTIME_DIR, SERVICE_PATH, SOCKET_PATH, STATE_DIR, SystemPaths, UDEV_RULE_PATH,
    };
    use serde_json::Value;
    use std::path::Path;

    /// What a CI setup from a user's binary leaves in `sys`: the units, the udev rule and the
    /// root-owned copy the unit runs.
    fn install(sys: &SystemPaths) {
        let exe = Path::new("/home/u/bin/propel-engine");
        let file = sys.host(exe);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "propel").unwrap();
        std::fs::create_dir_all(sys.path("etc")).unwrap();
        std::fs::write(sys.path("etc/group"), "propel:x:990:\n").unwrap();
        propel_core::setup::integrate(
            sys,
            &Systemd::new(Some("inactive")),
            &propel_core::setup::IntegrateOptions {
                ci: true,
                exe,
                member: None,
                force_gvisor: false,
                build_id: "b1",
                daemon: &|| propel_core::setup::RunningDaemon::Stopped,
            },
        )
        .unwrap();
    }

    /// Root on a Linux host with propel set up, its daemon `d` (`propel.service` in `sd`'s state).
    fn root_ctx(d: &Daemon, sd: &Systemd) -> Ctx {
        let ctx = root_ctx_bare(d, sd);
        if !ctx.system.path(SERVICE_PATH).exists() {
            install(&ctx.system);
        }
        ctx
    }

    /// Root on host `d` without installing anything.
    fn root_ctx_bare(d: &Daemon, sd: &Systemd) -> Ctx {
        Ctx {
            is_root: true,
            runner: std::sync::Arc::new(sd.clone()),
            ..d.ctx()
        }
    }

    /// The daemon's own directories under `ctx`'s sysroot, with something in each, and a mount
    /// table to check them against.
    fn daemon_dirs(ctx: &Ctx) -> (PathBuf, PathBuf) {
        let (data, run) = (ctx.system.path(STATE_DIR), ctx.system.path(RUNTIME_DIR));
        std::fs::create_dir_all(data.join("snapshots")).unwrap();
        std::fs::create_dir_all(run.join("shm")).unwrap();
        let mi = ctx.system.path("proc/self/mountinfo");
        std::fs::create_dir_all(mi.parent().unwrap()).unwrap();
        std::fs::write(
            &mi,
            format!("40 22 0:40 / {}/shm rw - tmpfs propel rw\n", run.display()),
        )
        .unwrap();
        (data, run)
    }

    #[test]
    fn linux_needs_root() {
        let dir = tempfile::tempdir().unwrap();
        let r = uninstall(
            || Ok(Ctx::for_tests(dir.path())),
            &["--json", "--force", "--purge"],
        );
        assert_eq!(r.code, 8, "{}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::EnvUnsupported);
        assert_eq!(
            e.details.unwrap()["remedy"],
            "sudo propel-engine uninstall --force --purge"
        );
        let r = uninstall(|| Ok(Ctx::for_tests(dir.path())), &[]);
        assert!(r.err.contains("sudo propel-engine uninstall\n"), "{}", r.err);
    }

    #[test]
    fn linux_removes_the_units_and_files_and_keeps_the_data() {
        let d = Daemon::start();
        let sd = Systemd::new(Some("inactive"));
        let (data, run) = daemon_dirs(&root_ctx(&d, &sd));
        let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--json"]);
        assert_eq!(r.code, 0, "{}", r.err);
        let v = r.json();
        assert_eq!(v["schema"], "propel.uninstall/v1");
        assert_eq!(v["vm"], Value::Null);
        assert_eq!(v["units"], json!(["propel.socket", "propel.service"]));
        assert_eq!(v["purged"], json!([]));
        let removed: Vec<&str> = v["removed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        for want in [
            "/usr/local/lib/propel/propel-engine",
            "/usr/local/lib/propel",
            "/etc/systemd/system/propel.service",
            "/etc/systemd/system/propel.socket",
            "/etc/udev/rules.d/99-propel-kvm.rules",
        ] {
            assert!(removed.contains(&want), "{want}: {removed:?}");
        }
        let ctx = d.ctx();
        for rel in [SERVICE_PATH, SOCKET_PATH, UDEV_RULE_PATH, LIB_DIR] {
            assert!(!ctx.system.path(rel).exists(), "{rel}");
        }
        assert!(data.exists() && run.exists(), "no --purge");
        // The inactive service was never woken to ask whether it is busy.
        assert!(d.calls().is_empty(), "{:?}", d.calls());
        assert_eq!(
            sd.lines()[..2],
            [
                "systemctl show -p ActiveState --value propel.service",
                "systemctl disable --now propel.socket propel.service"
            ]
        );

        // Again: nothing left to remove.
        let r = uninstall(|| Ok(root_ctx_bare(&d, &sd)), &[]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(
            r.out,
            "Nothing to remove: propel isn't set up here.\n\
             Kept the daemon's data (snapshots, images, volumes) in /var/lib/propel: `sudo propel-engine uninstall --purge` removes it.\n"
        );
    }

    #[test]
    fn linux_refuses_a_busy_daemon_unless_forced() {
        let d = Daemon::start();
        d.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
        // `activating` is no answer that it is stopped: the daemon is asked.
        let sd = Systemd::new(Some("activating"));
        let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--json"]);
        assert_eq!(r.code, 2, "{}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::InUse);
        assert!(
            e.message
                .contains("runs 1 instance(s) and 0 build(s) (ins_01JQ8000000000000000000001)"),
            "{}",
            e.message
        );
        assert_eq!(e.details.unwrap()["hint"], "sudo propel-engine uninstall --force");
        assert!(d.ctx().system.path(SERVICE_PATH).exists(), "nothing removed");
        assert!(!sd.lines().iter().any(|l| l.contains("disable")));
        // The hint keeps --purge.
        let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--json", "--purge"]);
        assert_eq!(
            r.error().error.details.unwrap()["hint"],
            "sudo propel-engine uninstall --force --purge"
        );

        // Forced: not even asked.
        let n = d.calls().len();
        let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--force"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(d.calls().len(), n);
        assert!(
            r.out.starts_with(
                "Stopped and disabled propel.socket, propel.service.\n  removed /usr/local/lib/propel/propel-engine\n"
            ),
            "{}",
            r.out
        );
        assert!(!d.ctx().system.path(SERVICE_PATH).exists());
    }

    /// `--purge` removes the daemon's own directories, never the `PROPEL_HOME` or
    /// `PROPEL_RUN_DIR` the caller's environment (`sudo -E`) names.
    #[test]
    fn linux_purge_removes_the_daemons_directories_and_nothing_of_the_callers() {
        let d = Daemon::start();
        let sd = Systemd::new(Some("active"));
        let ctx = root_ctx(&d, &sd);
        let (data, run) = daemon_dirs(&ctx);
        std::fs::create_dir_all(ctx.propel_home.join("snapshots")).unwrap();
        let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--json", "--purge"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.json()["purged"], json!(["/var/lib/propel", "/run/propel"]));
        assert!(!data.exists() && !run.exists());
        assert!(
            ctx.propel_home.join("snapshots").exists() && ctx.run_dir.exists(),
            "the caller's directories stay"
        );
        assert!(
            sd.lines().contains(&format!("umount {}/shm", run.display())),
            "{:?}",
            sd.lines()
        );
        let r = uninstall(|| Ok(root_ctx_bare(&d, &sd)), &["--purge", "--force"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.out, "Nothing to remove: propel isn't set up here.\n");
    }

    #[test]
    fn linux_purge_refuses_before_anything_is_removed() {
        let d = Daemon::start();
        let sd = Systemd::new(Some("inactive"));
        let ctx = root_ctx(&d, &sd);
        let (data, _) = daemon_dirs(&ctx);
        std::fs::remove_file(ctx.system.path("proc/self/mountinfo")).unwrap();
        let r = uninstall(|| Ok(root_ctx(&d, &sd)), &["--json", "--purge"]);
        assert_eq!(r.code, 8, "{}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::EnvUnsupported);
        assert!(
            e.message.contains("/var/lib/propel: the mount table"),
            "{}",
            e.message
        );
        assert!(ctx.system.path(SERVICE_PATH).exists() && data.exists());
        assert!(!sd.lines().iter().any(|l| l.contains("disable")));
    }

    #[test]
    fn linux_a_daemon_that_cant_be_asked_is_reported() {
        // No unit, no session daemon to start, no socket: the probe's own error, before anything
        // is removed; `--force` doesn't ask.
        let dir = tempfile::tempdir().unwrap();
        let ctx = || {
            Ok(Ctx {
                is_root: true,
                runner: std::sync::Arc::new(Systemd::new(Some("inactive"))),
                ..Ctx::for_tests(dir.path())
            })
        };
        let r = uninstall(ctx, &["--json"]);
        assert_eq!(r.code, 3, "{}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::DaemonUnreachable);
        assert!(
            e.message
                .starts_with("can't tell whether the propel daemon is busy ("),
            "{}",
            e.message
        );
        assert_eq!(e.details.unwrap()["hint"], "sudo propel-engine uninstall --force");
        assert_eq!(uninstall(ctx, &["--json", "--force"]).code, 0);
        // This host's own socket named explicitly is no other host.
        assert_eq!(
            uninstall(ctx, &["--host", "unix:/run/propel/propel.sock", "--force"]).code,
            0
        );
    }

    // ---- macOS ----

    #[cfg(target_os = "macos")]
    mod mac {
        use super::*;
        use propel_core::assets::AssetStore;
        use propel_proto::api::BackendId;

        const WORLD: &str = "volumes/vol_01JQ7Z0000000000000000000A";

        /// A Mac that is set up as `ctx`'s, with a world, or that an earlier version's VM is on, or both.
        struct Mac {
            dir: tempfile::TempDir,
        }

        impl Mac {
            fn new(set_up: bool, old_vm: bool) -> Mac {
                let m = Mac {
                    dir: crate::testkit::short_dir(),
                };
                if set_up {
                    m.set_up();
                    std::fs::create_dir_all(m.home().join(WORLD)).unwrap();
                }
                if old_vm {
                    std::fs::create_dir_all(m.home().join("lima/propel-vm")).unwrap();
                }
                m
            }

            fn set_up(&self) {
                crate::testkit::set_up(&self.home());
            }

            fn home(&self) -> PathBuf {
                self.dir.path().join("home")
            }

            fn ctx(&self, root: bool) -> Ctx {
                Ctx {
                    platform: crate::ctx::Platform::Mac,
                    is_root: root,
                    ..Ctx::for_tests(self.dir.path())
                }
            }

            fn run(&self, args: &[&str]) -> Run {
                uninstall(|| Ok(self.ctx(false)), args)
            }

            /// What is left: the assets, the world, the old VM.
            fn left(&self) -> (bool, bool, bool) {
                let record = AssetStore::new(&self.home()).installed_lock_for(BackendId::Hvf);
                let there = |p: &str| self.home().join(p).is_dir();
                (record.is_file(), there(WORLD), there("lima/propel-vm"))
            }
        }

        /// The VM of earlier versions stays, purge or not, and each run says so and how it goes.
        #[test]
        fn the_vm_of_earlier_versions_is_never_taken_for_gone() {
            let m = Mac::new(true, true);
            let says = "The Lima VM of earlier versions is still there";
            for (args, left) in [
                (&[][..], (false, true, true)),
                (&["--purge"], (false, false, true)),
                (&["--purge"], (false, false, true)),
            ] {
                let r = m.run(args);
                assert_eq!((r.code, m.left()), (0, left), "{}", r.err);
                assert!(
                    r.out.contains(says)
                        && r.out
                            .contains("to delete it, with every world and snapshot in it: "),
                    "{}",
                    r.out
                );
                assert_eq!(r.out.contains("Kept the daemon's data"), left.1, "{}", r.out);
            }
            let v = m.run(&["--json"]).json();
            let old = crate::mac::old_vm::OldVm::find(&m.home()).unwrap();
            assert_eq!(
                v["old_vm"],
                json!({"path": old.path, "stop": old.stop, "delete": old.delete, "docs": old.docs})
            );
            // Without one, not a word of it.
            let m = Mac::new(true, false);
            let r = m.run(&["--json"]);
            assert_eq!(r.code, 0, "{}", r.err);
            assert_eq!(r.json().get("old_vm"), None);
            assert_eq!(r.json()["vm"], Value::Null);
            assert!(!m.run(&["--purge"]).out.contains("Lima"));
        }

        /// With the VM gone, what those versions kept beside it goes with the first uninstall, set up or not.
        #[test]
        fn what_the_vm_of_earlier_versions_leaves_behind_goes() {
            let m = Mac::new(false, false);
            let lima = m.home().join("lima");
            std::fs::create_dir_all(&lima).unwrap();
            std::fs::write(lima.join(".propel-bridge.lock"), "").unwrap();
            let r = m.run(&["--json"]);
            assert_eq!(
                (r.code, r.json()["removed"].clone()),
                (0, json!([lima])),
                "{}",
                r.err
            );
            assert!(!lima.exists());
        }

        /// A home that Propel was never set up in may have directories of the same names.
        #[test]
        fn nothing_goes_from_a_home_that_isnt_propels() {
            let m = Mac::new(false, false);
            let theirs = ["hot", "images", "volumes", "worlds", "runtime", "lima"].map(|d| m.home().join(d));
            for d in &theirs {
                std::fs::create_dir_all(d).unwrap();
            }
            let r = m.run(&["--purge"]);
            assert_eq!(
                r.out, "Nothing to remove: propel isn't set up here.\n",
                "{}",
                r.err
            );
            assert!(theirs.iter().all(|d| d.is_dir()));
            // Set up there, an uninstall takes them along, and leaves nothing for a later one.
            m.set_up();
            let r = m.run(&[]);
            assert_eq!(r.code, 0, "{}", r.err);
            let left: Vec<_> = theirs.iter().filter(|d| d.exists()).collect();
            assert_eq!(left, [&theirs[5]]);
        }

        #[test]
        fn nothing_goes_while_the_daemon_is_busy_or_for_root() {
            let m = Mac::new(true, false);
            let all = (true, true, false);
            for args in [&["--json"][..], &["--json", "--purge", "--force"]] {
                let r = uninstall(|| Ok(m.ctx(true)), args);
                assert_eq!((r.code, m.left()), (8, all), "{}", r.err);
                assert!(r.err.contains("without sudo"), "{}", r.err);
            }
            let d = Daemon::start();
            d.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
            let run = |args: &[&str]| {
                uninstall(
                    || {
                        Ok(Ctx {
                            run_dir: d.ctx().run_dir,
                            ..m.ctx(false)
                        })
                    },
                    args,
                )
            };
            for (args, hint) in [
                (&["--json"][..], "propel-engine uninstall --force"),
                (&["--json", "--purge"], "propel-engine uninstall --force --purge"),
            ] {
                let r = run(args);
                assert_eq!((r.code, m.left()), (2, all), "{}", r.err);
                let e = r.error().error;
                assert_eq!(e.code, ErrorCode::InUse);
                assert!(
                    e.message.starts_with("the propel daemon runs 1 instance(s)"),
                    "{}",
                    e.message
                );
                assert_eq!(e.details.unwrap()["hint"], hint);
            }
        }

        /// A setup that was cut short is removed as one that wasn't. The API token goes with `--purge` only.
        #[test]
        fn a_setup_that_was_cut_short_goes_as_well() {
            let m = Mac::new(false, false);
            let r = m.run(&["--purge"]);
            assert_eq!(
                r.out, "Nothing to remove: propel isn't set up here.\n",
                "{}",
                r.err
            );
            assert!(!m.home().exists());
            let (runtime, token) = (AssetStore::new(&m.home()).runtime, m.home().join("api-token"));
            std::fs::create_dir_all(runtime.join("dl")).unwrap();
            std::fs::write(runtime.join(".lock"), "").unwrap();
            std::fs::write(&token, "t").unwrap();
            let r = m.run(&["--json"]);
            assert_eq!(r.code, 0, "{}", r.err);
            assert_eq!(r.json()["removed"], json!([runtime]));
            assert!(token.exists() && !runtime.exists());
            // With nothing set up any more, and no data: a purge still takes the token.
            let r = m.run(&["--json", "--purge"]);
            assert_eq!((r.code, token.exists()), (0, false), "{}", r.err);
            assert_eq!(r.json()["purged"], json!([token]));
            assert!(m.run(&["--purge"]).out.starts_with("Nothing to remove"));
        }
    }
}

// ---- Windows: the WSL2 bridge (on every host) ----

/// A distro that runs this build's daemon, its token mirrored, and the rootfs cached.
fn pc() -> Pc {
    let p = Pc::running("b1");
    std::fs::create_dir_all(cache(&p)).unwrap();
    std::fs::write(cache(&p).join(ROOTFS_FILE), "rootfs").unwrap();
    std::fs::create_dir_all(&p.b.distro_dir).unwrap();
    p
}

fn cache(p: &Pc) -> PathBuf {
    p.home().join(crate::wsl::CACHE_DIR)
}

fn run(p: &Pc, args: &[&str]) -> Run {
    uninstall(|| Ok(p.ctx()), args)
}

fn unregisters(p: &Pc) -> usize {
    p.wsl
        .calls()
        .iter()
        .filter(|c| c.starts_with("--unregister"))
        .count()
}

#[test]
fn wsl_keeps_the_distro_without_purge() {
    let p = pc();
    let r = run(&p, &["--json"]);
    assert_eq!(r.code, 2, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    assert!(
        e.message.starts_with("propel holds every snapshot"),
        "{}",
        e.message
    );
    assert_eq!(unregisters(&p), 0);
    assert!(p.b.token_path().exists());
}

/// `--purge` removes the files Propel made in the distro's and the cache directory, and each
/// directory only once that empties it: under a `PROPEL_HOME` of the user's choosing they may
/// hold the user's files.
#[test]
fn wsl_purge_removes_only_what_propel_created() {
    let p = pc();
    let rootfs = cache(&p).join(ROOTFS_FILE);
    let partial = cache(&p).join(format!(".{}.123-0.tmp", ROOTFS_FILE));
    std::fs::write(&partial, "").unwrap();
    let (mine, disk) = (cache(&p).join("mine.iso"), p.b.distro_dir.join("other.vhdx"));
    std::fs::write(&mine, "").unwrap();
    std::fs::write(&disk, "").unwrap();
    let r = run(&p, &["--json", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["vm"], json!({"name": "propel", "deleted": true}));
    assert_eq!(v["removed"], json!([p.b.token_path().to_str().unwrap()]));
    assert_eq!(
        v["purged"],
        json!([partial.to_str().unwrap(), rootfs.to_str().unwrap()])
    );
    assert_eq!(unregisters(&p), 1);
    assert!(mine.exists() && disk.exists(), "the user's files stay");
    assert!(!rootfs.exists() && !partial.exists());

    // Once they are the user's no more, a second purge removes the empty directories.
    std::fs::remove_file(&mine).unwrap();
    std::fs::remove_file(&disk).unwrap();
    let r = run(&p, &["--json", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json()["purged"],
        json!([cache(&p).to_str().unwrap(), p.b.distro_dir.to_str().unwrap()])
    );
    assert!(!cache(&p).exists() && !p.b.distro_dir.exists());
    assert!(p.home().exists(), "PROPEL_HOME itself stays");
}

/// `wsl.exe` gone: no distro can be reached, so the rest goes and a second run succeeds.
#[test]
fn wsl_without_wsl_exe_is_no_vm() {
    let p = pc();
    p.wsl.st().missing = true;
    let r = run(&p, &["--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["vm"]["deleted"], false);
    assert!(!p.b.token_path().exists());
    assert_eq!(run(&p, &["--json", "--purge"]).code, 0);
    assert_eq!(unregisters(&p), 0);
    // A WSL 1 distro is no missing tool: its refusal is the error.
    let p = pc();
    p.wsl.st().wsl_version = 1;
    let r = run(&p, &["--json", "--purge"]);
    assert_eq!(r.code, 8, "{}", r.err);
    assert!(p.b.token_path().exists());
}

#[test]
fn wsl_refuses_a_busy_distro_unless_forced() {
    let p = pc();
    p.wsl.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let r = run(&p, &["--json", "--purge"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::InUse);
    assert_eq!(unregisters(&p), 0);
    let r = run(&p, &["--purge", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with("Deleted propel with everything in it.\n"),
        "{}",
        r.out
    );
}

/// The distro is registered with WSL, not kept in the client's directory: with that directory
/// gone (another `PROPEL_HOME`, deleted by hand) it is still found, and deleted with `--purge`.
#[test]
fn wsl_finds_the_distro_without_the_clients_directory() {
    let mut p = Pc::running("b1");
    p.b.home = p.home().join("gone");
    let r = run(&p, &["--json"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::InvalidArgument);
    let r = run(&p, &["--json", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["vm"], json!({"name": "propel", "deleted": true}));
    assert_eq!(unregisters(&p), 1);
    // Asking the daemon whether it is busy mirrored its token (a 401 does): deleted with the distro.
    assert!(!p.b.token_path().exists());
    // Never set up: nothing to delete, and no directory made to lock.
    let mut p = Pc::absent();
    p.b.home = p.home().join("gone");
    let r = run(&p, &["--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "propel doesn't exist; nothing to delete.\n");
    assert!(!p.b.home.exists());
}

/// Without a distro, the leftovers go without --purge, and the lock stays (never unlinked once
/// released: a waiter would lock a removed file).
#[test]
fn wsl_without_a_distro_removes_the_leftovers_and_keeps_the_lock() {
    let p = Pc::absent();
    std::fs::write(p.b.token_path(), "t").unwrap();
    let r = run(&p, &["--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["vm"]["deleted"], false);
    assert_eq!(v["removed"], json!([p.b.token_path()]));
    assert!(p.b.lock_path().exists());
}

/// A running distro whose daemon doesn't answer (timing out mid-build, say) may be busy: refused
/// unless forced, never taken for idle.
#[test]
fn wsl_a_daemon_that_cant_be_asked_is_refused_unless_forced() {
    let p = pc();
    p.wsl.halt();
    let r = run(&p, &["--json", "--purge"]);
    assert_eq!(r.code, 3, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::DaemonUnreachable);
    assert!(
        e.message
            .starts_with("can't tell whether the daemon in propel is busy"),
        "{}",
        e.message
    );
    assert_eq!(
        e.details.unwrap()["hint"],
        "propel-engine uninstall --force --purge"
    );
    assert_eq!(unregisters(&p), 0);
    assert_eq!(run(&p, &["--json", "--purge", "--force"]).code, 0);
    assert_eq!(unregisters(&p), 1);
}

/// A distro listed as stopped is still asked: a daemon that answers busy is refused. One that sleeps
/// runs nothing.
#[test]
fn wsl_a_distro_listed_stopped_is_asked_and_a_sleeping_one_deleted() {
    let p = pc();
    p.wsl.fake.state().prepares_in_flight = 1;
    p.wsl.st().running = false;
    let r = run(&p, &["--json", "--purge"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::InUse);
    assert_eq!(unregisters(&p), 0);
    let p = p.stopped();
    let r = run(&p, &["--json", "-q", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["vm"]["deleted"], true);
    assert_eq!(run(&p, &["-q"]).out, "");
}

#[test]
fn wsl_a_failed_delete_keeps_the_token() {
    let p = pc();
    p.wsl.st().fail.push((
        "--unregister",
        propel_core::PropelError::Internal("the disk is in use".into()),
    ));
    let r = run(&p, &["--json", "--purge"]);
    assert_eq!(r.code, 1, "{}", r.err);
    assert!(p.b.token_path().exists() && cache(&p).exists());
}

/// `--host` / `PROPEL_HOST` naming another daemon is refused, never ignored: uninstall removes
/// this host's own.
#[test]
fn another_hosts_daemon_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let r = uninstall(
        || Ok(Ctx::for_tests(dir.path())),
        &["--host", "http://server:7171", "--json", "--force", "--purge"],
    );
    assert_eq!(r.code, 2, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    assert!(
        e.message
            .contains("not the one --host / PROPEL_HOST names (http://server:7171)"),
        "{}",
        e.message
    );
    // Nor is the daemon in the distro ever at a Unix socket of this host's.
    let p = pc();
    let r = run(&p, &["--host", "unix:/run/propel/propel.sock", "--purge"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(unregisters(&p), 0);
}
