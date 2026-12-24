//! `propel-engine uninstall`: on Linux against a temp sysroot, a scripted systemd and the fake
//! daemon on its socket; on macOS against a fake `limactl` whose VM runs the fake daemon; on
//! Windows against a fake `wsl.exe` (those run on every host).

use crate::ctx::Ctx;
use crate::testkit::{FakeWsl, Run, run_ctx, wsl_bridge};
use propel_core::Result;
use propel_proto::ErrorCode;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

fn uninstall(ctx: impl FnOnce() -> Result<Ctx>, args: &[&str]) -> Run {
    let mut a = vec!["uninstall"];
    a.extend_from_slice(args);
    run_ctx(ctx, &a)
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::testkit::{Daemon, FakeLima, Systemd, bridge, lima_socket};
    use propel_core::setup::{
        LIB_DIR, RUNTIME_DIR, SERVICE_PATH, SOCKET_PATH, STATE_DIR, SystemPaths, UDEV_RULE_PATH,
    };
    use serde_json::Value;
    use std::path::Path;
    use std::sync::Mutex;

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
            runner: Box::new(sd.clone()),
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
                runner: Box::new(Systemd::new(Some("inactive"))),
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

    // ---- macOS: the Lima bridge ----

    struct Mac {
        dir: tempfile::TempDir,
        lima: Arc<FakeLima>,
        b: crate::lima::Bridge,
    }

    impl Mac {
        /// A Mac set up with `lima`'s VM: the mirrored token, the bridge's lock and Lima's state.
        fn new(lima: impl FnOnce(&Path) -> Arc<FakeLima>) -> Mac {
            let m = Mac::bare(lima);
            std::fs::write(m.token(), "t\n").unwrap();
            std::fs::create_dir_all(m.b.lima_home.join("_config")).unwrap();
            drop(crate::bridge::VmBridge::lock(&m.b).unwrap());
            m
        }

        /// A Mac with nothing of propel's on it but what `lima` made.
        fn bare(lima: impl FnOnce(&Path) -> Arc<FakeLima>) -> Mac {
            let dir = crate::testkit::short_dir();
            let lima = lima(&lima_socket(dir.path()));
            let b = bridge(dir.path(), lima.clone(), "b1");
            Mac { dir, lima, b }
        }

        fn ctx(&self) -> Ctx {
            Ctx {
                bridge: Some(Arc::new(self.b.clone())),
                ..Ctx::for_tests(self.dir.path())
            }
        }

        fn run(&self, args: &[&str]) -> Run {
            uninstall(|| Ok(self.ctx()), args)
        }

        fn token(&self) -> PathBuf {
            self.dir.path().join("api-token")
        }

        fn deletes(&self) -> usize {
            self.lima
                .calls()
                .iter()
                .filter(|c| c.starts_with("delete"))
                .count()
        }
    }

    #[test]
    fn bridged_keeps_the_vm_and_its_data_without_purge() {
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        let r = m.run(&["--json"]);
        assert_eq!(r.code, 2, "{}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        assert!(
            e.message
                .starts_with("propel-vm holds every snapshot, image and volume"),
            "{}",
            e.message
        );
        assert_eq!(e.details.unwrap()["hint"], "propel-engine uninstall --purge");
        assert_eq!(m.deletes(), 0);
        assert!(m.token().exists());
        let r = m.run(&["--force"]);
        assert!(
            r.err.contains("hint:  propel-engine uninstall --force --purge"),
            "{}",
            r.err
        );
        assert_eq!(m.deletes(), 0);
    }

    #[test]
    fn bridged_purge_deletes_the_vm_its_files_and_limas_state() {
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        // What `limactl delete` may leave of the VM's directory, and a file of the user's under
        // a PROPEL_HOME of their choosing.
        std::fs::create_dir_all(m.b.lima_home.join("propel-vm")).unwrap();
        std::fs::write(m.b.lima_home.join("notes.txt"), "mine").unwrap();
        let r = m.run(&["--json", "--purge"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(
            r.json(),
            json!({
                "schema": "propel.uninstall/v1",
                "vm": {"name": "propel-vm", "deleted": true},
                "units": [],
                "removed": [m.token().to_str().unwrap()],
                "purged": [
                    m.b.lima_home.join("_config").to_str().unwrap(),
                    m.b.lima_home.join("propel-vm").to_str().unwrap(),
                ],
            })
        );
        assert!(r.err.contains("Deleting propel-vm…"), "{}", r.err);
        assert!(m.lima.calls().contains(&"delete --force propel-vm".to_owned()));
        assert!(!m.token().exists() && !m.b.lima_home.join("_config").exists());
        assert!(
            crate::bridge::VmBridge::lock_path(&m.b).exists() && m.b.lima_home.join("notes.txt").exists(),
            "the held lock and what isn't Lima's stay"
        );

        // Again: no VM, nothing to remove, still a success (with --purge or without).
        let r = m.run(&["--purge"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.out, "propel-vm doesn't exist; nothing to delete.\n");
        assert_eq!(m.run(&[]).code, 0);
        assert_eq!(m.deletes(), 1);
    }

    /// Without a VM, the leftovers go without --purge, and the lock stays (never unlinked once
    /// released: a waiter would lock a removed file).
    #[test]
    fn bridged_without_a_vm_removes_the_leftovers_and_keeps_the_lock() {
        let m = Mac::new(FakeLima::new);
        let r = m.run(&["--json"]);
        assert_eq!(r.code, 0, "{}", r.err);
        let v = r.json();
        assert_eq!(v["vm"]["deleted"], false);
        assert_eq!(v["removed"], json!([m.token().to_str().unwrap()]));
        assert!(crate::bridge::VmBridge::lock_path(&m.b).exists());
        assert!(m.b.lima_home.join("_config").exists());
    }

    /// A Mac never set up: no Lima home is made for the lock, and `limactl` isn't asked.
    #[test]
    fn bridged_on_a_mac_never_set_up_creates_nothing() {
        let m = Mac::bare(FakeLima::new);
        let r = m.run(&["--purge"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.out, "propel-vm doesn't exist; nothing to delete.\n");
        assert!(!m.b.lima_home.exists());
        assert!(m.lima.calls().is_empty(), "{:?}", m.lima.calls());
    }

    /// `limactl` uninstalled: no VM can be reached, so the rest goes and a second run succeeds.
    #[test]
    fn bridged_without_limactl_is_no_vm() {
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        m.lima.st().fail.push((
            "list",
            propel_core::PropelError::EnvUnsupported {
                message: "limactl is not installed (or not on PATH)".into(),
                remedy: Some(crate::lima::INSTALL_LIMA.into()),
            },
        ));
        let r = m.run(&["--json"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.json()["vm"]["deleted"], false);
        assert!(!m.token().exists());
        assert_eq!(m.run(&["--json"]).code, 0);
        assert_eq!(m.deletes(), 0);
        // Any other refusal of the list is the error.
        m.lima.st().fail = vec![(
            "list",
            propel_core::PropelError::EnvUnsupported {
                message: "Lima is too old".into(),
                remedy: None,
            },
        )];
        assert_eq!(m.run(&["--json"]).code, 8);
    }

    #[test]
    fn bridged_refuses_a_busy_vm_unless_forced() {
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        m.lima.fake.state().prepares_in_flight = 1;
        let r = m.run(&["--json", "--purge"]);
        assert_eq!(r.code, 2, "{}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::InUse);
        assert!(
            e.message
                .starts_with("propel-vm runs 0 instance(s) and 1 build(s); uninstalling ends them"),
            "{}",
            e.message
        );
        assert_eq!(
            e.details.unwrap()["hint"],
            "propel-engine uninstall --force --purge"
        );
        assert_eq!(m.deletes(), 0);
        assert!(m.token().exists());

        let r = m.run(&["--force", "--purge"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(
            r.out
                .starts_with("Deleted propel-vm with everything in it.\n  removed "),
            "{}",
            r.out
        );
        assert!(
            r.out.contains(&format!(
                "  purged  {}\n",
                m.b.lima_home.join("_config").display()
            )),
            "{}",
            r.out
        );
        assert!(!m.b.lima_home.join("_config").exists() && !m.token().exists());
    }

    /// A running VM whose daemon doesn't answer (timing out mid-build, say) may be busy: refused
    /// unless forced, never taken for idle.
    #[test]
    fn bridged_a_daemon_that_cant_be_asked_is_refused_unless_forced() {
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        m.lima.halt();
        let r = m.run(&["--json", "--purge"]);
        assert_eq!(r.code, 3, "{}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::DaemonUnreachable);
        assert!(
            e.message
                .starts_with("can't tell whether the daemon in propel-vm is busy"),
            "{}",
            e.message
        );
        assert_eq!(
            e.details.unwrap()["hint"],
            "propel-engine uninstall --force --purge"
        );
        assert_eq!(m.deletes(), 0);
        assert_eq!(m.run(&["--json", "--purge", "--force"]).code, 0);
        assert_eq!(m.deletes(), 1);
    }

    /// A VM listed as stopped (a listing that failed reads so) is still asked: a daemon that
    /// answers busy is refused.
    #[test]
    fn bridged_a_vm_listed_stopped_whose_daemon_answers_busy_is_refused() {
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        m.lima.fake.state().prepares_in_flight = 1;
        m.lima.st().running = false;
        let r = m.run(&["--json", "--purge"]);
        assert_eq!(r.code, 2, "{}", r.err);
        assert_eq!(r.error().error.code, ErrorCode::InUse);
        assert_eq!(m.deletes(), 0);
    }

    #[test]
    fn bridged_a_sleeping_vm_is_deleted_without_its_daemon_answering() {
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        m.lima.fake.state().prepares_in_flight = 1;
        m.lima.halt();
        m.lima.st().running = false;
        let r = m.run(&["--json", "-q", "--purge"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.json()["vm"]["deleted"], true);
        assert_eq!(m.run(&["-q"]).out, "");
    }

    #[test]
    fn bridged_a_failed_delete_keeps_the_token() {
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        m.lima.st().fail.push((
            "delete",
            propel_core::PropelError::Internal("limactl delete failed".into()),
        ));
        let r = m.run(&["--json", "--purge"]);
        assert_eq!(r.code, 1, "{}", r.err);
        assert!(m.token().exists() && m.b.lima_home.exists());
    }

    /// A Mac that runs Propel by itself beside what an earlier setup left it, both in one home.
    #[cfg(target_os = "macos")]
    mod beside_a_vm {
        use super::*;
        use propel_core::assets::AssetStore;
        use propel_proto::api::BackendId;

        const WORLD: &str = "volumes/vol_01JQ7Z0000000000000000000A";

        struct Both(Mac);

        impl Both {
            fn new(lima: impl FnOnce(&Path) -> Arc<FakeLima>) -> Both {
                let b = Both(Mac::new(lima));
                b.set_up();
                std::fs::create_dir_all(b.home().join(WORLD)).unwrap();
                b
            }

            /// As `setup --backend hvf` does.
            fn set_up(&self) {
                let runtime = AssetStore::new(self.home()).runtime;
                std::fs::create_dir_all(runtime.join("dl")).unwrap();
                std::fs::write(self.record(), "{}").unwrap();
            }

            fn home(&self) -> &Path {
                self.0.dir.path()
            }

            fn record(&self) -> PathBuf {
                AssetStore::new(self.home()).installed_lock_for(BackendId::Hvf)
            }

            /// As [`Ctx::from_env`] makes it, but that `root` may be whoever runs it.
            fn ctx(&self, root: bool) -> Ctx {
                Ctx {
                    propel_home: self.home().into(),
                    run_dir: crate::ctx::default_run(self.home()),
                    native: crate::native::installed(self.home()),
                    is_root: root,
                    ..self.0.ctx()
                }
            }

            fn run(&self, args: &[&str]) -> Run {
                uninstall(|| Ok(self.ctx(false)), args)
            }

            /// What there is of the two: the assets, a world, the VM.
            fn left(&self) -> (bool, bool, bool) {
                let world = self.home().join(WORLD).is_dir();
                (self.record().is_file(), world, self.0.lima.st().exists)
            }
        }

        #[test]
        fn stays_with_every_world_until_a_purge() {
            let b = Both::new(|s| FakeLima::running(s, "b1"));
            let r = b.run(&[]);
            assert_eq!((r.code, b.left()), (0, (false, true, true)), "{}", r.err);
            assert!(
                r.out.contains("Kept the daemon's data")
                    && r.out.contains("The Lima VM an earlier setup made stays"),
                "{}",
                r.out
            );
            assert!(b.0.token().exists(), "it is the VM's");
            assert!(!AssetStore::new(b.home()).runtime.exists());
            // Again: what is left is only to go with --purge, and none of it goes before that is said.
            let r = b.run(&["--json"]);
            assert_eq!((r.code, b.left()), (2, (false, true, true)), "{}", r.err);
            let e = r.error().error;
            assert!(
                e.message
                    .contains(&format!("but for those in {}", b.home().display())),
                "{}",
                e.message
            );
            let r = b.run(&["--purge"]);
            assert_eq!((r.code, b.left()), (0, (false, false, false)), "{}", r.err);
        }

        #[test]
        fn goes_with_it_in_one_purge() {
            let b = Both::new(|s| FakeLima::running(s, "b1"));
            let r = b.run(&["--json", "--purge"]);
            assert_eq!((r.code, b.left()), (0, (false, false, false)), "{}", r.err);
            let v = r.json();
            assert_eq!(v["vm"], json!({"name": "propel-vm", "deleted": true}));
            let home = |p: &str| json!(b.home().join(p));
            assert_eq!(v["removed"], json!([home("runtime"), home("api-token")]));
            assert_eq!(
                v["purged"],
                json!([home("volumes"), home("lima/_config"), home("lima/propel-vm")])
            );
            // Nothing is left that a second run would find.
            assert_eq!(
                std::fs::read_dir(b.home()).unwrap().count(),
                1,
                "the VM's token's place"
            );
            let r = b.run(&["--json", "--purge"]);
            assert_eq!(r.code, 0, "{}", r.err);
            let v = r.json();
            assert_eq!((&v["removed"], &v["purged"]), (&json!([]), &json!([])));
            assert!(!b.home().join("daemon.lock").exists() && !b.ctx(false).run_dir.exists());
        }

        #[test]
        fn what_refuses_one_refuses_both() {
            let b = Both::new(|s| FakeLima::running(s, "b1"));
            let all = (true, true, true);
            // The VM is busy.
            b.0.lima.fake.state().prepares_in_flight = 1;
            let r = b.run(&["--json", "--purge"]);
            assert_eq!((r.code, b.left()), (2, all), "{}", r.err);
            assert!(r.err.contains("propel-vm runs"), "{}", r.err);
            // Left as it is by a run that lets it be.
            let r = b.run(&["--json"]);
            assert_eq!((r.code, b.left()), (0, (false, true, true)), "{}", r.err);
            b.set_up();
            // The Mac's own daemon is.
            b.0.lima.fake.state().prepares_in_flight = 0;
            let own = propel_core::daemon::fake::FakeBackend::new();
            own.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
            let sock = b.ctx(false).run_dir.join("propel.sock");
            let _own = Daemon::start_on(&sock, own);
            let r = b.run(&["--json", "--purge"]);
            assert_eq!((r.code, b.left()), (2, all), "{}", r.err);
            assert!(
                r.err.contains("the propel daemon runs 1 instance(s)"),
                "{}",
                r.err
            );
            // Root's files would be in the way of the user's.
            for args in [&["--json"][..], &["--json", "--purge", "--force"]] {
                let r = uninstall(|| Ok(b.ctx(true)), args);
                assert_eq!((r.code, b.left()), (8, all), "{}", r.err);
                assert!(r.err.contains("without sudo"), "{}", r.err);
            }
            assert_eq!(b.0.deletes(), 0);
        }

        /// Without a VM the token is this Mac's own. A setup that was cut short is removed as one that
        /// wasn't.
        #[test]
        fn is_not_needed_for_what_a_mac_has_by_itself() {
            let m = Mac::bare(FakeLima::new);
            std::fs::write(m.token(), "t").unwrap();
            let b = Both(m);
            let runtime = AssetStore::new(b.home()).runtime;
            std::fs::create_dir_all(runtime.join("dl")).unwrap();
            let r = b.run(&["--json"]);
            assert_eq!(r.code, 0, "{}", r.err);
            let v = r.json();
            assert_eq!((&v["vm"], &v["removed"]), (&Value::Null, &json!([runtime])));
            assert!(b.0.token().exists() && !runtime.exists());
            b.set_up();
            let r = b.run(&["--purge"]);
            assert_eq!(r.code, 0, "{}", r.err);
            assert!(
                !r.out.contains("Lima") && !r.out.contains("propel-vm"),
                "{}",
                r.out
            );
            assert!(!b.0.token().exists() && !b.0.b.lima_home.exists());
            assert!(b.0.lima.calls().is_empty(), "{:?}", b.0.lima.calls());
        }
    }

    /// On a terminal the progress is the spinner's, cleared once done.
    #[test]
    fn bridged_progress_goes_to_a_live_spinner() {
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let m = Mac::new(|s| FakeLima::running(s, "b1"));
        let term = crate::ui::Term {
            live_err: true,
            ..crate::ui::Term::plain()
        };
        let buf = Buf::default();
        let mut sp = crate::ui::Spinner::live(
            Box::new(buf.clone()),
            term,
            std::time::Duration::from_millis(5),
            std::time::Duration::ZERO,
        );
        let a = crate::cli::UninstallArgs {
            force: false,
            purge: true,
        };
        let ctx = m.ctx();
        let mut err = Vec::new();
        let r = crate::vm::with_progress(&mut sp, crate::Out::plain(false, false, 0), &mut err, |say| {
            crate::uninstall::client(&ctx, crate::native::Left::default(), &a, say)
        })
        .unwrap();
        assert!(r.vm.unwrap().deleted);
        assert!(err.is_empty(), "nothing besides the spinner");
        let drawn = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(drawn.contains("Deleting propel-vm"), "{drawn:?}");
    }
}

// ---- Windows: the WSL2 bridge (on every host) ----

struct Pc {
    dir: tempfile::TempDir,
    wsl: Arc<FakeWsl>,
    b: crate::wsl::WslBridge,
}

impl Pc {
    /// A distro that runs this build's daemon, its token mirrored, and the rootfs cached.
    fn running() -> Pc {
        let wsl = FakeWsl::running("b1");
        let dir = tempfile::tempdir().unwrap();
        let b = wsl_bridge(dir.path(), wsl.clone(), "b1");
        let p = Pc { dir, wsl, b };
        crate::bridge::VmBridge::mirror_token(&p.b).unwrap();
        std::fs::create_dir_all(p.cache()).unwrap();
        std::fs::write(p.cache().join(crate::wsl::ROOTFS_FILE), "rootfs").unwrap();
        std::fs::create_dir_all(&p.b.distro_dir).unwrap();
        p
    }

    fn cache(&self) -> PathBuf {
        self.dir.path().join(crate::wsl::CACHE_DIR)
    }

    fn token(&self) -> PathBuf {
        crate::bridge::VmBridge::token_path(&self.b)
    }

    fn run(&self, args: &[&str]) -> Run {
        uninstall(
            || {
                Ok(Ctx {
                    bridge: Some(Arc::new(self.b.clone())),
                    ..Ctx::for_tests(self.dir.path())
                })
            },
            args,
        )
    }

    fn unregisters(&self) -> usize {
        self.wsl
            .calls()
            .iter()
            .filter(|c| c.starts_with("--unregister"))
            .count()
    }
}

#[test]
fn wsl_keeps_the_distro_without_purge() {
    let p = Pc::running();
    let r = p.run(&["--json"]);
    assert_eq!(r.code, 2, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    assert!(
        e.message.starts_with("propel holds every snapshot"),
        "{}",
        e.message
    );
    assert_eq!(p.unregisters(), 0);
    assert!(p.token().exists());
}

/// `--purge` removes the files Propel made in the distro's and the cache directory, and each
/// directory only once that empties it: under a `PROPEL_HOME` of the user's choosing they may
/// hold the user's files.
#[test]
fn wsl_purge_removes_only_what_propel_created() {
    let p = Pc::running();
    let rootfs = p.cache().join(crate::wsl::ROOTFS_FILE);
    let partial = p.cache().join(format!(".{}.123-0.tmp", crate::wsl::ROOTFS_FILE));
    std::fs::write(&partial, "").unwrap();
    let (mine, disk) = (p.cache().join("mine.iso"), p.b.distro_dir.join("other.vhdx"));
    std::fs::write(&mine, "").unwrap();
    std::fs::write(&disk, "").unwrap();
    let r = p.run(&["--json", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["vm"], json!({"name": "propel", "deleted": true}));
    assert_eq!(v["removed"], json!([p.token().to_str().unwrap()]));
    assert_eq!(
        v["purged"],
        json!([partial.to_str().unwrap(), rootfs.to_str().unwrap()])
    );
    assert_eq!(p.unregisters(), 1);
    assert!(mine.exists() && disk.exists(), "the user's files stay");
    assert!(!rootfs.exists() && !partial.exists());

    // Once they are the user's no more, a second purge removes the empty directories.
    std::fs::remove_file(&mine).unwrap();
    std::fs::remove_file(&disk).unwrap();
    let r = p.run(&["--json", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json()["purged"],
        json!([p.cache().to_str().unwrap(), p.b.distro_dir.to_str().unwrap()])
    );
    assert!(!p.cache().exists() && !p.b.distro_dir.exists());
    assert!(p.dir.path().exists(), "PROPEL_HOME itself stays");
}

/// `wsl.exe` gone: no distro can be reached, so the rest goes and a second run succeeds.
#[test]
fn wsl_without_wsl_exe_is_no_vm() {
    let p = Pc::running();
    p.wsl.st().missing = true;
    let r = p.run(&["--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["vm"]["deleted"], false);
    assert!(!p.token().exists());
    assert_eq!(p.run(&["--json", "--purge"]).code, 0);
    assert_eq!(p.unregisters(), 0);
    // A WSL 1 distro is no missing tool: its refusal is the error.
    let p = Pc::running();
    p.wsl.st().wsl_version = 1;
    let r = p.run(&["--json", "--purge"]);
    assert_eq!(r.code, 8, "{}", r.err);
    assert!(p.token().exists());
}

#[test]
fn wsl_refuses_a_busy_distro_unless_forced() {
    let p = Pc::running();
    p.wsl.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    let r = p.run(&["--json", "--purge"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::InUse);
    assert_eq!(p.unregisters(), 0);
    let r = p.run(&["--purge", "--force"]);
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
    let wsl = FakeWsl::running("b1");
    let dir = tempfile::tempdir().unwrap();
    let b = wsl_bridge(&dir.path().join("gone"), wsl.clone(), "b1");
    let run = |args: &[&str]| {
        uninstall(
            || {
                Ok(Ctx {
                    bridge: Some(Arc::new(b.clone())),
                    ..Ctx::for_tests(dir.path())
                })
            },
            args,
        )
    };
    let r = run(&["--json"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::InvalidArgument);
    let r = run(&["--json", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["vm"], json!({"name": "propel", "deleted": true}));
    assert_eq!(
        wsl.calls()
            .iter()
            .filter(|c| c.starts_with("--unregister"))
            .count(),
        1
    );
    // Asking the daemon whether it is busy mirrored its token (WSL's health does on a 401):
    // deleted with the distro.
    assert!(!crate::bridge::VmBridge::token_path(&b).exists());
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
    // A bridged client's daemon is never at a Unix socket of this host's either.
    let p = Pc::running();
    let r = uninstall(
        || {
            Ok(Ctx {
                bridge: Some(Arc::new(p.b.clone())),
                ..Ctx::for_tests(p.dir.path())
            })
        },
        &["--host", "unix:/run/propel/propel.sock", "--purge"],
    );
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(p.unregisters(), 0);
}
