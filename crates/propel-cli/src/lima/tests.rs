use super::*;
use crate::testkit::{FakeLima, LIMA_LIST, PAYLOAD, bridge, lima_socket};
use propel_core::duration::HumanDuration;
use propel_core::macos::VmShape;
use propel_proto::ErrorCode;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// Where the VM's binary was before the rename to `propel-engine` (its `ppl` alias beside it).
const PRE_RENAME_BIN: &str = "/usr/local/bin/propel";

/// The bridge's status lines, collected.
#[derive(Default)]
struct Said(Vec<String>);
impl Said {
    fn f(&mut self) -> impl FnMut(&str) + '_ {
        |m| self.0.push(m.to_owned())
    }
    fn any(&self, s: &str) -> bool {
        self.0.iter().any(|l| l.contains(s))
    }
}

fn spec_shape() -> VmShape {
    VmShape {
        cpus: 8,
        memory_gib: 11,
        disk_gib: 60,
        nested: true,
    }
}

// ---- limactl list ----

/// `LIMA_LIST` is the real `limactl list --json` of Lima 2.3.1 for an instance created from this
/// template (`limactl create --tty=false --name propel-vm`; captured on a Linux host, so with
/// `vmType: qemu` swapped in — the only change — and user, paths and timezone redacted).
#[test]
fn parses_real_limactl_list_output() {
    let i = parse_list(LIMA_LIST, VM).unwrap().unwrap();
    assert_eq!(i.name, "propel-vm");
    assert_eq!(i.status, "Stopped");
    assert!(!i.running());
    assert_eq!(i.cpus, Some(8));
    assert_eq!(i.memory, Some(11 << 30));
    assert_eq!(i.disk, Some(60 << 30));
    assert_eq!(i.arch.as_deref(), Some("aarch64"));
    assert_eq!(i.vm_type.as_deref(), Some("qemu"));
    assert_eq!(i.dir, Some(PathBuf::from("/tmp/lh/propel-vm")));
    assert_eq!(parse_list(LIMA_LIST, "default").unwrap(), None);
    // Lima prints nothing (a warning on stderr) when there are no instances.
    assert_eq!(parse_list("", VM).unwrap(), None);
    // Several instances: one object per line.
    let other = LIMA_LIST.replace("\"name\":\"propel-vm\"", "\"name\":\"default\"");
    let both = format!("{other}\n{}", LIMA_LIST.replace("Stopped", "Running"));
    assert!(parse_list(&both, VM).unwrap().unwrap().running());
    let e = parse_list("{not json", VM).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(e.to_string().contains("limactl list --json"), "{e}");
}

/// The capture came from [`render`]'s output, so Lima itself parsed this template: its config
/// echoes every field spec §5.5 fixes, with Lima's own `{{.Dir}}` / `{{.User}}` expanded.
#[test]
fn the_template_is_what_lima_accepted() {
    let v: serde_json::Value = serde_json::from_str(LIMA_LIST.trim()).unwrap();
    let c = &v["config"];
    assert_eq!(c["arch"], "aarch64");
    assert_eq!(c["nestedVirtualization"], true);
    assert_eq!(c["cpus"], 8);
    assert_eq!(c["memory"], "11GiB");
    assert_eq!(c["disk"], "60GiB");
    assert_eq!(c["containerd"]["system"], false);
    assert_eq!(c["containerd"]["user"], false);
    assert_eq!(c.get("mounts"), None, "no mounts");
    let img = &c["images"][0];
    let rendered = render(spec_shape());
    assert!(rendered.contains(img["location"].as_str().unwrap()));
    assert!(rendered.contains(img["digest"].as_str().unwrap()));
    let pf = c["portForwards"].as_array().unwrap();
    assert_eq!(pf.len(), 4);
    assert_eq!(pf[0]["guestSocket"], "/run/propel/propel.sock");
    assert_eq!(pf[0]["hostSocket"], "/tmp/lh/propel-vm/sock/propel.sock");
    assert_eq!(
        (pf[1]["guestPort"].as_u64(), pf[1]["hostPort"].as_u64()),
        (Some(7171), Some(7171))
    );
    // A loopback port range, the same on both sides (captured when it covered 8 slots; its
    // span is the render test's).
    assert_eq!(pf[2]["guestIP"], "127.0.0.1");
    assert_eq!(pf[2]["hostIP"], "127.0.0.1");
    assert_eq!(pf[2]["guestPortRange"], pf[2]["hostPortRange"]);
    assert_eq!(pf[2]["guestPortRange"][0], 25600);
    assert_eq!(pf[3]["guestPortRange"], serde_json::json!([1, 65535]));
    assert_eq!(pf[3]["ignore"], true);
    let script = c["provision"][0]["script"].as_str().unwrap();
    assert_eq!(c["provision"][0]["mode"], "system");
    assert!(script.contains("usermod -aG propel \"u\""), "{script}");
    assert!(script.contains("/etc/tmpfiles.d/propel-thp.conf"));
    assert!(script.contains("install -d -m 0755 /run/propel"));
}

#[test]
fn the_template_renders_the_shape_and_pins_a_dated_image() {
    let y = render(VmShape {
        cpus: 6,
        memory_gib: 10,
        disk_gib: 80,
        nested: true,
    });
    assert!(!y.contains("@@"), "every placeholder is filled");
    for want in [
        "vmType: vz\n",
        "nestedVirtualization: true\n",
        "arch: aarch64\n",
        "cpus: 6\n",
        "memory: \"10GiB\"\n",
        "disk: \"80GiB\"\n",
        "mounts: []\n",
        "hostSocket: \"{{.Dir}}/sock/propel.sock\"",
        "usermod -aG propel \"{{.User}}\"",
        "echo 'w /sys/kernel/mm/transparent_hugepage/enabled - - - - always'",
    ] {
        assert!(y.contains(want), "{want}");
    }
    // An M1/M2's VM has no nested virtualization (its daemon runs gVisor); nothing else changes.
    let plain = render(VmShape {
        cpus: 6,
        memory_gib: 10,
        disk_gib: 80,
        nested: false,
    });
    assert_eq!(
        plain,
        y.replace("nestedVirtualization: true\n", "nestedVirtualization: false\n")
    );
    // Every slot `propel-engine serve`'s defaults may bind: the running ones and the asleep
    // gateways.
    let last =
        25600 + (8 + crate::cli::DEFAULT_MAX_ASLEEP) * u32::from(propel_core::recipe::PORTS_PER_SLOT) - 1;
    for side in ["guest", "host"] {
        let want = format!("{side}PortRange: [25600, {last}]");
        assert!(y.contains(&want), "{want}");
    }
    // A dated release (never the mutable `current`), arm64, with a real-looking digest.
    let url = y
        .lines()
        .find_map(|l| l.trim().strip_prefix("- location: "))
        .unwrap()
        .trim_matches('"');
    assert!(
        url.starts_with("https://cloud-images.ubuntu.com/releases/noble/release-2")
            && url.ends_with("/ubuntu-24.04-server-cloudimg-arm64.img"),
        "{url}"
    );
    let digest = y
        .lines()
        .find_map(|l| l.trim().strip_prefix("digest: \"sha256:"))
        .unwrap()
        .trim_end_matches('"');
    assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
}

// ---- payload ----

#[test]
fn payloads_and_the_stub() {
    let e = Payload {
        bytes: b"",
        sha256: None,
    }
    .require()
    .unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert_eq!(
        e.details().unwrap()["remedy"],
        "cargo xtask dist --target aarch64-apple-darwin"
    );
    assert_eq!(PAYLOAD.require().unwrap(), PAYLOAD.bytes);
    // What this test build embeds: a stub unless PROPEL_LINUX_AARCH64 was set.
    let p = Payload::embedded();
    assert_eq!(p.present(), p.sha256.is_some());
    if let Some(sha) = p.sha256 {
        assert_eq!(Sha256Hex::of(p.bytes).to_string(), sha);
        assert!(p.bytes.starts_with(b"\x7fELF"));
    }
}

// ---- the real limactl runner (driven through /bin/sh) ----

fn sh(home: &Path) -> RealLimactl {
    RealLimactl {
        program: PathBuf::from("/bin/sh"),
        lima_home: home.to_path_buf(),
    }
}

#[test]
fn real_limactl_sets_lima_home_and_reports_failures() {
    let d = tempfile::tempdir().unwrap();
    let l = sh(d.path());
    assert_eq!(
        l.run(&["-c", "printf %s \"$LIMA_HOME\""]).unwrap(),
        d.path().to_str().unwrap()
    );
    let e = l
        .run(&["-c", "for i in 1 2 3 4 5 6; do echo line$i >&2; done; exit 3"])
        .unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    let m = e.to_string();
    assert!(m.contains("`limactl -c"), "{m}");
    assert!(
        m.contains("line3 / line4 / line5 / line6") && !m.contains("line2"),
        "{m}"
    );
    assert!(m.contains('3'), "{m}");
    assert_eq!(l.attach(&["-c", "exit 7"]).unwrap(), 7);
    assert_eq!(l.attach(&["-c", "exit 0"]).unwrap(), 0);
    // Killed by a signal: 128 + it, as a shell reports it.
    assert_eq!(l.attach(&["-c", "kill -9 $$"]).unwrap(), 137);

    let missing = RealLimactl {
        program: d.path().join("no-limactl"),
        lima_home: d.path().to_path_buf(),
    };
    for e in [
        missing.run(&["list"]).unwrap_err(),
        missing.attach(&["shell"]).unwrap_err(),
    ] {
        assert_eq!(e.code(), ErrorCode::EnvUnsupported);
        assert_eq!(e.details().unwrap()["remedy"], "brew install lima");
    }
    // Not executable (a directory): an internal error, not "install Lima".
    let dir = RealLimactl {
        program: d.path().to_path_buf(),
        lima_home: d.path().to_path_buf(),
    };
    assert_eq!(dir.run(&["list"]).unwrap_err().code(), ErrorCode::Internal);
    assert_eq!(
        dir.run_within(&["list"], Duration::from_secs(1))
            .unwrap_err()
            .code(),
        ErrorCode::Internal
    );
}

/// `run_within`: what `run` returns, or an error once `limit` passes (the child killed).
#[test]
fn real_limactl_run_within_bounds_a_hung_child() {
    let d = tempfile::tempdir().unwrap();
    let l = sh(d.path());
    let long = Duration::from_secs(30);
    assert_eq!(
        l.run_within(&["-c", "printf %s \"$LIMA_HOME\""], long).unwrap(),
        d.path().to_str().unwrap()
    );
    // More than a pipe holds: drained while it runs.
    let big = l
        .run_within(&["-c", "head -c 200000 /dev/zero | tr '\\0' x"], long)
        .unwrap();
    assert_eq!(big.len(), 200_000);
    let e = l.run_within(&["-c", "echo nope >&2; exit 4"], long).unwrap_err();
    assert!(e.to_string().contains("nope"), "{e}");
    let t = Instant::now();
    let e = l
        .run_within(&["-c", "exec sleep 30"], Duration::from_millis(200))
        .unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(e.to_string().contains("gave no answer within 0.2 s"), "{e}");
    let missing = RealLimactl {
        program: d.path().join("no-limactl"),
        lima_home: d.path().to_path_buf(),
    };
    assert_eq!(
        missing.run_within(&["list"], long).unwrap_err().code(),
        ErrorCode::EnvUnsupported
    );
}

/// Every `limactl` runs in `/`, never the caller's directory — and never `LIMA_HOME`, which need
/// not exist yet: a missing working directory would fail the spawn with the `NotFound` that
/// reads as "Lima isn't installed".
#[test]
fn real_limactl_runs_in_root_even_before_lima_home_exists() {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("not-yet").join("lima");
    let l = sh(&home);
    assert_ne!(std::env::current_dir().unwrap(), Path::new("/"));
    assert_eq!(l.run(&["-c", "pwd"]).unwrap(), "/\n");
    assert_eq!(
        l.run_within(&["-c", "pwd"], Duration::from_secs(30)).unwrap(),
        "/\n"
    );
    assert_eq!(l.attach(&["-c", "[ \"$(pwd)\" = / ] || exit 9"]).unwrap(), 0);
    assert!(!home.exists(), "never created");
}

#[test]
fn stderr_tails() {
    assert_eq!(stderr_tail(b""), "no output");
    assert_eq!(stderr_tail(b"\n  \n"), "no output");
    assert_eq!(stderr_tail(b"a\n\nb\n"), "a / b");
}

// ---- the bridge ----

#[test]
fn bridge_paths_and_defaults() {
    let b = Bridge::real(Path::new("/h/.propel"), "b1");
    assert_eq!(b.lima_home, Path::new("/h/.propel/lima"));
    assert_eq!(b.socket, Path::new("/h/.propel/lima/propel-vm/sock/propel.sock"));
    assert_eq!(b.build_id, "b1");
    assert_eq!(b.timing.ready, Duration::from_secs(120));
    assert_eq!(b.timing.poll, Duration::from_millis(250));
    assert_eq!(b.timing.probe, Duration::from_secs(5));
    let c = b.client();
    assert!(c.bridged);
    assert_eq!(c.target, Target::Unix(b.socket.clone()));
    let dbg = format!("{b:?}");
    assert!(dbg.starts_with("Bridge {") && dbg.contains("lima_home"), "{dbg}");
}

#[test]
fn a_current_daemon_costs_one_request_and_no_limactl() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    let mut said = Said::default();
    let h = b.ensure(Policy::Strict, &mut said.f()).unwrap();
    assert_eq!(h.build_id, "b1");
    assert!(lima.calls().is_empty(), "{:?}", lima.calls());
    assert!(said.0.is_empty());
}

#[test]
fn a_dead_socket_starts_the_vm() {
    let d = tempfile::tempdir().unwrap();
    let sock = lima_socket(d.path());
    // No socket at all, then a stale one (a listener that went away: connection refused).
    for stale in [false, true] {
        let lima = FakeLima::new(&sock);
        lima.fake.state().build_id = Some("b1".into());
        lima.st().exists = true;
        if stale {
            std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
            let _ = std::fs::remove_file(&sock);
            drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        }
        let b = bridge(d.path(), lima.clone(), "b1");
        let mut said = Said::default();
        b.ensure(Policy::Strict, &mut said.f()).unwrap();
        assert_eq!(lima.calls(), ["list --json", "start --tty=false propel-vm"]);
        assert!(said.any("Starting propel-vm"), "{:?}", said.0);
        lima.halt();
    }
}

#[test]
fn an_absent_vm_needs_setup_and_limactl_errors_surface() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    let b = bridge(d.path(), lima.clone(), "b1");
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(e.to_string().contains("run `propel-engine setup`"), "{e}");

    lima.st().exists = true;
    lima.st().fail.push((
        "start",
        PropelError::Internal("`limactl start` failed: boom".into()),
    ));
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("boom"), "{e}");

    lima.st().fail = vec![(
        "list",
        PropelError::EnvUnsupported {
            message: "limactl is not installed".into(),
            remedy: Some("brew install lima".into()),
        },
    )];
    assert_eq!(
        b.ensure(Policy::Strict, &mut |_| {}).unwrap_err().code(),
        ErrorCode::EnvUnsupported
    );
}

#[test]
fn a_running_vm_gets_time_for_its_daemon() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    lima.fake.state().build_id = Some("b1".into());
    {
        let mut s = lima.st();
        s.exists = true;
        s.running = true;
    }
    let mut b = bridge(d.path(), lima.clone(), "b1");
    // It comes up a little later.
    let l2 = lima.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        l2.serve();
    });
    let mut said = Said::default();
    b.ensure(Policy::Strict, &mut said.f()).unwrap();
    t.join().unwrap();
    assert!(said.any("Waiting for the propel daemon"), "{:?}", said.0);
    let calls = lima.calls();
    assert!(
        !calls.is_empty() && calls.iter().all(|c| c == "list --json"),
        "no start for a running VM: {calls:?}"
    );

    // It never does.
    lima.halt();
    b.timing.ready = Duration::from_millis(100);
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(e.to_string().contains("propel-engine vm shell"), "{e}");
}

#[test]
fn an_idle_daemon_of_another_build_is_upgraded() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    lima.st().installs_build = Some("b1".into());
    let b = bridge(d.path(), lima.clone(), "b1");
    let mut said = Said::default();
    let h = b.ensure(Policy::Strict, &mut said.f()).unwrap();
    assert_eq!(h.build_id, "b1");
    assert!(said.any("Upgrading the propel daemon in propel-vm (build old → b1)"));
    assert!(said.any("✓ The daemon in propel-vm runs build b1"));
    let bin = d.path().join(PAYLOAD_FILE);
    assert_eq!(
        lima.calls(),
        [
            format!("copy {} propel-vm:/tmp/propel-engine.new", bin.display()),
            format!("shell --workdir / propel-vm sudo sh -c {INSTALL_SCRIPT}"),
            "shell --workdir / propel-vm sudo cat /var/lib/propel/api-token".into(),
        ]
    );
    assert_eq!(std::fs::read(&bin).unwrap(), PAYLOAD.bytes);
    assert_eq!(
        std::fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let token = d.path().join("api-token");
    assert_eq!(std::fs::read_to_string(&token).unwrap(), "guest-token\n");
    assert_eq!(
        std::fs::metadata(&token).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Done: the next command costs nothing.
    let n = lima.calls().len();
    b.ensure(Policy::Strict, &mut |_| {}).unwrap();
    assert_eq!(lima.calls().len(), n);
}

#[test]
fn an_upgrade_that_does_not_take_is_a_mismatch() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    lima.st().installs_build = Some("other".into());
    let b = bridge(d.path(), lima.clone(), "b1");
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    assert_eq!(e.exit_code(), 3);
    assert!(e.to_string().contains("of another build"), "{e}");
}

#[test]
fn a_busy_daemon_of_another_build_is_refused_or_tolerated() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    let b = bridge(d.path(), lima.clone(), "b1");
    // A disk tier being written or a push still pending is work an upgrade would cut short.
    for (instances, builds, disk, pushes) in [(1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 2)] {
        {
            let mut f = lima.fake.state();
            f.instances = (1..=instances)
                .map(|n| propel_core::daemon::fake::instance(n, None, "snp"))
                .collect();
            f.prepares_in_flight = builds;
            f.disk_tiers_pending = disk;
            f.pushes_pending = pushes;
        }
        let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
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
        let h = b.ensure(Policy::Lenient, &mut said.f()).unwrap();
        assert_eq!(h.build_id, "old");
        assert!(
            said.any("warning: the daemon in propel-vm is build old"),
            "{:?}",
            said.0
        );
    }
    assert_eq!(lima.ssh_calls(), 0, "nothing was installed");
}

#[test]
fn a_dev_build_cannot_upgrade() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    let mut b = bridge(d.path(), lima.clone(), "b1");
    b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    assert!(e.to_string().contains("cargo xtask lima-dev"), "{e}");
    b.ensure(Policy::Lenient, &mut |_| {}).unwrap();
    assert_eq!(lima.ssh_calls(), 0);
}

#[test]
fn another_api_version_is_never_tolerated() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let mut b = bridge(d.path(), lima.clone(), "b1");
    b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    let mut h = b.health().unwrap();
    h.api = 2;
    let e = b.handshake(h, Policy::Lenient, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
}

#[test]
fn extract_rewrites_only_a_changed_payload_and_tokens_must_exist() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    let p = b.extract().unwrap();
    let ino = std::fs::metadata(&p).unwrap().ino();
    b.extract().unwrap();
    assert_eq!(
        std::fs::metadata(&p).unwrap().ino(),
        ino,
        "unchanged: not rewritten"
    );
    std::fs::write(&p, b"older").unwrap();
    b.extract().unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), PAYLOAD.bytes);

    lima.st().token = "  ".into();
    let e = b.mirror_token().unwrap_err();
    assert!(e.to_string().contains("api-token is empty"), "{e}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_non_utf8_home_is_refused_before_ssh() {
    use std::os::unix::ffi::OsStrExt;
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join(std::ffi::OsStr::from_bytes(b"h\xff"));
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    let b = bridge(&home, lima.clone(), "b1");
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    let e = b.setup(spec_shape(), true, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert_eq!(lima.ssh_calls(), 0);
    // An absent VM: the rendered template's path is refused before `limactl create`.
    let lima = FakeLima::new(&lima_socket(d.path()));
    let e = bridge(&home, lima.clone(), "b1")
        .setup(spec_shape(), false, &mut |_| {})
        .unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert_eq!(lima.calls(), ["list --json"]);
}

#[test]
fn a_home_with_a_colon_is_refused_before_ssh() {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("a:b");
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    let b = bridge(&home, lima.clone(), "b1");
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("without ':'"), "{e}");
    assert_eq!(lima.ssh_calls(), 0);
}

// ---- concurrent commands ----

/// `n` threads run `ensure` at once against `lima`.
fn ensure_concurrently(d: &Path, lima: &Arc<FakeLima>, n: usize) {
    let barrier = Arc::new(std::sync::Barrier::new(n));
    let threads: Vec<_> = (0..n)
        .map(|_| {
            let b = bridge(d, lima.clone(), "b1");
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                b.ensure(Policy::Strict, &mut |_| {}).map(|h| h.build_id)
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap().unwrap(), "b1");
    }
}

#[test]
fn concurrent_commands_upgrade_an_idle_daemon_once() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    lima.st().installs_build = Some("b1".into());
    ensure_concurrently(d.path(), &lima, 4);
    let calls = lima.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("copy ")).count(),
        1,
        "{calls:?}"
    );
    assert!(d.path().join("lima").join(BRIDGE_LOCK).is_file());
}

#[test]
fn concurrent_commands_start_a_stopped_vm_once() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    lima.fake.state().build_id = Some("b1".into());
    lima.st().exists = true;
    ensure_concurrently(d.path(), &lima, 4);
    let calls = lima.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("start ")).count(),
        1,
        "{calls:?}"
    );
}

#[test]
fn a_held_bridge_lock_holds_back_everything_but_a_current_daemon() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    let held = b.lock().unwrap();
    // A current daemon needs no lock.
    b.ensure(Policy::Strict, &mut |_| {}).unwrap();
    // A daemon of another build waits for the holder (here: a command upgrading it).
    lima.fake.state().build_id = Some("old".into());
    lima.st().installs_build = Some("b1".into());
    let b2 = b.clone();
    let t = std::thread::spawn(move || b2.ensure(Policy::Strict, &mut |_| {}).map(|h| h.build_id));
    std::thread::sleep(Duration::from_millis(150));
    assert!(!t.is_finished());
    assert_eq!(lima.ssh_calls(), 0);
    lima.fake.state().build_id = Some("b1".into());
    drop(held);
    assert_eq!(t.join().unwrap().unwrap(), "b1");
    assert_eq!(lima.ssh_calls(), 0, "the holder already upgraded it");
}

// ---- status ----

#[test]
fn status_never_starts_anything() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    let b = bridge(d.path(), lima.clone(), "b1");
    let s = b.status().unwrap();
    assert_eq!(s.status, "absent");
    assert_eq!((s.cpus, s.memory_gib, s.disk_gib), (None, None, None));
    assert_eq!(s.daemon, None);

    lima.st().exists = true;
    let s = b.status().unwrap();
    assert_eq!(s.status, "stopped");
    assert_eq!((s.cpus, s.memory_gib, s.disk_gib), (Some(8), Some(11), Some(60)));
    assert_eq!((s.daemon.as_ref(), s.daemon_error.as_ref()), (None, None));

    lima.st().running = true;
    let s = b.status().unwrap();
    assert_eq!(s.status, "running");
    assert!(s.daemon_error.is_some(), "running, nothing answers");

    lima.serve();
    let s = b.status().unwrap();
    let dm = s.daemon.unwrap();
    assert_eq!(
        (dm.build_id.as_str(), dm.current, dm.instances),
        ("fake", false, 0)
    );
    assert_eq!(lima.calls(), ["list --json"; 4]);
}

// ---- setup ----

#[test]
fn setup_creates_starts_installs_and_is_idempotent() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    lima.st().installs_build = Some("b1".into());
    let b = bridge(d.path(), lima.clone(), "b1");
    let mut said = Said::default();
    let r = b.setup(spec_shape(), false, &mut said.f()).unwrap();
    assert!(r.created && r.started && r.installed);
    assert_eq!((r.schema, r.platform), ("propel.setup/v1", "macos"));
    assert_eq!(r.build_id, "b1");
    assert_eq!(r.vm.status, "running");
    assert!(r.vm.daemon.as_ref().unwrap().current);
    assert_eq!(r.token, d.path().join("api-token"));
    let yaml = d.path().join("lima").join(RENDERED);
    assert_eq!(std::fs::read_to_string(&yaml).unwrap(), render(spec_shape()));
    let calls = lima.calls();
    assert_eq!(calls[0], "list --json");
    assert_eq!(
        calls[1],
        format!("create --tty=false --name propel-vm {}", yaml.display())
    );
    assert_eq!(calls[2..4], ["list --json", "start --tty=false propel-vm"]);
    assert_eq!(lima.ssh_calls(), 3, "copy, install, token");
    // The install writes the default idle timeout (15 min, then power off).
    assert!(
        lima.calls()
            .iter()
            .any(|c| c.contains(INSTALL_SCRIPT) && c.contains(IDLE_DROPIN)),
        "{:?}",
        lima.calls()
    );
    assert!(said.any("Creating propel-vm (8 CPUs, 11 GiB memory, 60 GiB disk"));
    assert!(said.any("Installing propel-engine b1"));

    // Again: nothing to do, no SSH.
    let n = calls.len();
    let r = b.setup(spec_shape(), false, &mut |_| {}).unwrap();
    assert!(!r.created && !r.started && !r.installed);
    assert_eq!(lima.calls()[n..], ["list --json", "list --json"]);

    // --force reinstalls.
    let r = b.setup(spec_shape(), true, &mut |_| {}).unwrap();
    assert!(r.installed && !r.created);
    assert_eq!(lima.ssh_calls(), 6);

    // A stopped VM is started, and its daemon (installed: the token is mirrored) waited for,
    // not reinstalled.
    lima.halt();
    lima.st().running = false;
    let ssh = lima.ssh_calls();
    let r = b.setup(spec_shape(), false, &mut |_| {}).unwrap();
    assert!(r.started && !r.installed && !r.created);
    assert_eq!(lima.ssh_calls(), ssh);

    // A missing token reinstalls.
    lima.halt();
    lima.st().running = false;
    std::fs::remove_file(d.path().join("api-token")).unwrap();
    let r = b.setup(spec_shape(), false, &mut |_| {}).unwrap();
    assert!(r.started && r.installed && !r.created);
}

#[test]
fn setup_restarts_a_vm_whose_socket_forward_predates_the_group() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    {
        let mut s = lima.st();
        s.exists = true;
        s.running = true;
        s.installs_build = Some("b1".into());
    }
    let mut b = bridge(d.path(), lima.clone(), "b1");
    b.timing.ready = Duration::from_millis(100);
    let mut said = Said::default();
    let r = b.setup(spec_shape(), false, &mut said.f()).unwrap();
    assert!(r.installed && !r.started);
    assert!(said.any("Restarting propel-vm"), "{:?}", said.0);
    assert!(lima.calls().iter().any(|c| c == "stop propel-vm"));

    // And when even that doesn't answer, setup fails with where to look.
    lima.halt();
    lima.st().dead_starts = 2;
    lima.st().running = false;
    let e = b.setup(spec_shape(), true, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
}

#[test]
fn setup_refusals() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    let mut b = bridge(d.path(), lima.clone(), "b1");
    // The installed daemon reports another build.
    lima.st().installs_build = Some("other".into());
    let e = b.setup(spec_shape(), false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::VersionMismatch);
    // A dev build has nothing to install: refused before any limactl call.
    let lima = FakeLima::new(&lima_socket(d.path()));
    b.limactl = lima.clone();
    b.payload = Payload {
        bytes: b"",
        sha256: None,
    };
    assert_eq!(
        b.setup(spec_shape(), false, &mut |_| {}).unwrap_err().code(),
        ErrorCode::EnvUnsupported
    );
    assert!(lima.calls().is_empty());
}

/// A `limactl` whose `create` "succeeds" without creating anything.
struct Hollow;
impl Limactl for Hollow {
    fn run(&self, _: &[&str]) -> Result<String> {
        Ok(String::new())
    }
    fn attach(&self, _: &[&str]) -> Result<i32> {
        Ok(0)
    }
}

#[test]
fn setup_notices_a_create_that_created_nothing() {
    let d = tempfile::tempdir().unwrap();
    let b = Bridge::new(d.path(), Arc::new(Hollow), PAYLOAD, "b1");
    let e = b.setup(spec_shape(), false, &mut |_| {}).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(e.to_string().contains("isn't listed"), "{e}");
    assert_eq!(Hollow.attach(&[]).unwrap(), 0);
}

// ---- idle timeout ----

#[test]
fn idle_timeouts_parse_display_and_default_to_15m() {
    let min = |m: u64| IdleTimeout::After(HumanDuration::from_secs(m * 60));
    assert_eq!(IdleTimeout::default(), min(15));
    assert_eq!(IdleTimeout::default().to_string(), "15m");
    for (s, want) in [
        ("off", IdleTimeout::Off),
        ("OFF", IdleTimeout::Off),
        ("0", IdleTimeout::Off),
        ("0s", IdleTimeout::Off),
        ("1m", min(1)),
        ("15m", min(15)),
        ("2h", min(120)),
        ("1h30m", min(90)),
    ] {
        assert_eq!(s.parse::<IdleTimeout>().unwrap(), want, "{s}");
    }
    assert_eq!(min(90).to_string(), "1h30m");
    assert_eq!(IdleTimeout::Off.to_string(), "off");
    let e = "30s".parse::<IdleTimeout>().unwrap_err();
    assert!(e.contains("at least 1m"), "{e}");
    let e = "soon".parse::<IdleTimeout>().unwrap_err();
    assert!(e.contains("(or `off`)"), "{e}");
}

#[test]
fn the_idle_dropin_adds_idle_exit_and_poweroff_or_records_off() {
    let on = idle_dropin(IdleTimeout::default());
    assert!(
        on.ends_with(
            "[Service]\nExecStart=\nExecStart=/usr/local/bin/propel-engine serve --idle-exit 15m --idle-poweroff\n"
        ),
        "{on}"
    );
    assert!(on.contains("After 15m with no instance, build, disk tier or request"));
    let off = idle_dropin(IdleTimeout::Off);
    assert!(
        !off.contains("[Service]") && off.contains("Idle timeout off"),
        "{off}"
    );
    // It travels in single quotes.
    for d in [&on, &off] {
        assert!(!d.contains('\'') && !d.contains('`'), "{d}");
        assert!(d.lines().all(|l| !l.is_empty()));
    }
}

/// Runs `script` with `sh`, inside `dir` instead of `/`: the drop-in directory, the binary's
/// and the staging path moved there, and `systemctl` recorded (one line each) in `dir/log`.
/// Like systemd, `systemctl enable|disable` fails while there is no `propel.service` unit
/// ([`unit_in`]).
fn sh_in(dir: &Path, script: &str) -> Vec<String> {
    let script = moved(dir, script);
    let log = dir.join("log");
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "systemctl() {{ echo \"systemctl $*\" >> {log}; \
             case $1 in enable|disable) [ -e {unit} ] || {{ echo \"no unit: $*\" >&2; return 1; }};; esac; }}; \
             {script}",
            log = log.display(),
            unit = unit_in(dir).display()
        ))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// `text` with the VM's paths moved under `dir` (what [`sh_in`] runs).
fn moved(dir: &Path, text: &str) -> String {
    let root = dir.to_str().unwrap();
    text.replace("/etc/systemd/system", &format!("{root}/etc"))
        .replace("/usr/local/bin", &format!("{root}/bin"))
        .replace("/tmp/propel-engine.new", &format!("{root}/propel.new"))
}

fn dropin_in(dir: &Path) -> PathBuf {
    dir.join("etc/propel.service.d/lima-idle.conf")
}

/// Where [`sh_in`] keeps the `propel.service` unit `propel-engine setup` writes.
fn unit_in(dir: &Path) -> PathBuf {
    dir.join("etc/propel.service")
}

#[test]
fn the_idle_script_writes_the_dropin_and_restarts_the_daemon() {
    let d = tempfile::tempdir().unwrap();
    let t = IdleTimeout::After(HumanDuration::from_secs(15 * 60));
    std::fs::create_dir_all(d.path().join("etc")).unwrap();
    std::fs::write(unit_in(d.path()), "").unwrap();
    let log = sh_in(d.path(), &idle_script(t));
    assert_eq!(
        std::fs::read_to_string(dropin_in(d.path())).unwrap(),
        moved(d.path(), &idle_dropin(t))
    );
    assert_eq!(
        log,
        [
            "systemctl daemon-reload",
            "systemctl enable --quiet propel.service",
            "systemctl restart propel.service"
        ]
    );
    // Off replaces it, and the daemon starts only on demand again.
    std::fs::remove_file(d.path().join("log")).unwrap();
    let log = sh_in(d.path(), &idle_script(IdleTimeout::Off));
    assert_eq!(
        std::fs::read_to_string(dropin_in(d.path())).unwrap(),
        idle_dropin(IdleTimeout::Off)
    );
    assert_eq!(log[1], "systemctl disable --quiet propel.service");
    assert!(!d.path().join("etc/propel.service.d/lima-idle.conf.new").exists());
}

#[test]
fn the_install_script_is_one_line_with_the_default_idle_dropin() {
    let s = INSTALL_SCRIPT.strip_suffix('\n').unwrap();
    assert!(!s.contains('\n'), "one line, as the proven upgrade path ran");
    assert!(s.starts_with(&format!(
        "set -e; install -m 0755 {GUEST_STAGING} {GUEST_BIN}; rm -f {GUEST_STAGING};"
    )));
    // A drop-in still running the pre-rename binary runs this one's, its `--idle-exit` kept.
    assert!(
        s.contains(&format!(
            "if grep -q '^ExecStart={PRE_RENAME_BIN} serve' {IDLE_DROPIN}; then \
             sed 's#^ExecStart={PRE_RENAME_BIN} serve#ExecStart={GUEST_BIN} serve#' {IDLE_DROPIN} \
             > {IDLE_DROPIN}.new; mv {IDLE_DROPIN}.new {IDLE_DROPIN}; fi;"
        )),
        "the pre-rename drop-in migration"
    );
    assert!(
        s.contains(&format!(
            "fresh=; [ -e {IDLE_DROPIN} ] || {{ {}; fresh=1; }};",
            write_idle(IdleTimeout::default())
        )),
        "the default drop-in, written only where none exists"
    );
    // Enabled at boot only after `setup` wrote the unit (a fresh VM has none before).
    // A daemon that crash-looped into `start-limit-hit` (propel.socket wedged in
    // `service-start-limit-hit`) is reset first, so the restart always takes.
    // The pre-rename binaries go only once `setup` pointed the unit at this one, so a failed
    // setup leaves a daemon the unit can still start.
    assert!(s.ends_with(&format!(
        "{GUEST_BIN} --quiet setup; rm -f {PRE_RENAME_BIN} /usr/local/bin/ppl; \
         systemctl daemon-reload; \
         systemctl reset-failed propel.socket propel.service || true; [ -z \"$fresh\" ] || {}; \
         systemctl restart propel.service",
        boot_idle(IdleTimeout::default())
    )));
}

#[test]
fn the_install_script_writes_the_default_dropin_once_and_keeps_a_setting() {
    let d = tempfile::tempdir().unwrap();
    // A fresh VM: no unit until the new binary's `setup` writes it.
    let stage = |d: &Path| {
        std::fs::create_dir_all(d.join("bin")).unwrap();
        std::fs::write(
            d.join("propel.new"),
            format!(
                "#!/bin/sh\necho \"propel-engine $*\" >> {}\nmkdir -p {}; : > {}\n",
                d.join("log").display(),
                d.join("etc").display(),
                unit_in(d).display()
            ),
        )
        .unwrap();
    };
    stage(d.path());
    let log = sh_in(d.path(), INSTALL_SCRIPT);
    assert_eq!(
        std::fs::read_to_string(dropin_in(d.path())).unwrap(),
        moved(d.path(), &idle_dropin(IdleTimeout::default()))
    );
    assert_eq!(
        log,
        [
            "propel-engine --quiet setup",
            "systemctl daemon-reload",
            "systemctl reset-failed propel.socket propel.service",
            "systemctl enable --quiet propel.service",
            "systemctl restart propel.service"
        ]
    );
    assert!(d.path().join("bin/propel-engine").exists() && !d.path().join("propel.new").exists());
    // An upgrade keeps what `vm config --idle-timeout` set (off here).
    std::fs::write(dropin_in(d.path()), idle_dropin(IdleTimeout::Off)).unwrap();
    std::fs::remove_file(d.path().join("log")).unwrap();
    stage(d.path());
    let log = sh_in(d.path(), INSTALL_SCRIPT);
    assert_eq!(
        std::fs::read_to_string(dropin_in(d.path())).unwrap(),
        idle_dropin(IdleTimeout::Off)
    );
    assert_eq!(
        log,
        [
            "propel-engine --quiet setup",
            "systemctl daemon-reload",
            "systemctl reset-failed propel.socket propel.service",
            "systemctl restart propel.service"
        ],
        "no enable: the setting is kept"
    );
}

/// A VM installed before the rename: its `propel` and `ppl` go, and its drop-in (a custom
/// `--idle-exit` here) runs `propel-engine serve` from now on, the setting and comments kept.
#[test]
fn the_install_script_upgrades_a_pre_rename_vm_keeping_its_idle_setting() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::create_dir_all(dir.join("etc/propel.service.d")).unwrap();
    std::fs::write(unit_in(dir), "").unwrap();
    std::fs::write(dir.join("bin/propel"), "old").unwrap();
    std::fs::write(dir.join("bin/ppl"), "old").unwrap();
    let old = "# Installed by propel on macOS; change it with: propel vm config --idle-timeout DUR|off\n\
               # After 2h with no instance\n[Service]\nExecStart=\n\
               ExecStart=/usr/local/bin/propel serve --idle-exit 2h --idle-poweroff\n";
    std::fs::write(dropin_in(dir), moved(dir, old)).unwrap();
    // A failed `setup` stops the script before the old binary goes: the unit it hasn't
    // rewritten still names one that exists.
    std::fs::write(dir.join("propel.new"), "#!/bin/sh\nexit 1\n").unwrap();
    let failed = std::process::Command::new("sh")
        .arg("-c")
        .arg(moved(dir, INSTALL_SCRIPT))
        .status()
        .unwrap();
    assert!(!failed.success());
    assert!(dir.join("bin/propel").exists() && dir.join("bin/ppl").exists());
    std::fs::write(dir.join("propel.new"), "#!/bin/sh\nexit 0\n").unwrap();
    let log = sh_in(dir, INSTALL_SCRIPT);
    assert_eq!(
        std::fs::read_to_string(dropin_in(dir)).unwrap(),
        moved(
            dir,
            &old.replace(
                "/usr/local/bin/propel serve",
                "/usr/local/bin/propel-engine serve"
            )
        )
    );
    assert!(!dir.join("etc/propel.service.d/lima-idle.conf.new").exists());
    assert!(!dir.join("bin/propel").exists() && !dir.join("bin/ppl").exists());
    assert!(dir.join("bin/propel-engine").exists());
    assert!(
        !log.iter().any(|l| l.starts_with("systemctl enable")),
        "the setting is kept: {log:?}"
    );
    // Already renamed: left alone.
    let current = moved(
        dir,
        &idle_dropin(IdleTimeout::After(HumanDuration::from_secs(7200))),
    );
    std::fs::write(dropin_in(dir), &current).unwrap();
    std::fs::write(dir.join("propel.new"), "#!/bin/sh\nexit 0\n").unwrap();
    sh_in(dir, INSTALL_SCRIPT);
    assert_eq!(std::fs::read_to_string(dropin_in(dir)).unwrap(), current);
}

/// A VM whose drop-in has the default of before gets today's; 30 minutes that somebody sets from now
/// on are theirs.
#[test]
fn the_install_script_moves_the_earlier_default_to_todays() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    for p in ["bin", "etc/propel.service.d"] {
        std::fs::create_dir_all(dir.join(p)).unwrap();
    }
    std::fs::write(unit_in(dir), "").unwrap();
    let half_hour = idle_dropin(IdleTimeout::After(HumanDuration::from_secs(30 * 60)));
    let earlier = half_hour.replace("# Written by propel on ", "# Installed by propel on ");
    assert_ne!(earlier, half_hour);
    for (there, want) in [
        (&earlier, idle_dropin(IdleTimeout::default())),
        (&half_hour, half_hour.clone()),
        (&earlier.replace("30m", "45m"), earlier.replace("30m", "45m")),
        (
            &earlier.replace("30m", "30m30s"),
            earlier.replace("30m", "30m30s"),
        ),
    ] {
        std::fs::write(dropin_in(dir), moved(dir, there)).unwrap();
        std::fs::write(dir.join("propel.new"), "#!/bin/sh\nexit 0\n").unwrap();
        sh_in(dir, INSTALL_SCRIPT);
        assert_eq!(
            std::fs::read_to_string(dropin_in(dir)).unwrap(),
            moved(dir, &want)
        );
    }
}

#[test]
fn set_idle_timeout_is_one_ssh_session() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    b.set_idle_timeout(IdleTimeout::Off).unwrap();
    assert_eq!(
        lima.calls(),
        [format!(
            "shell --workdir / propel-vm sudo sh -c {}",
            idle_script(IdleTimeout::Off)
        )]
    );
}

// ---- a sleeping VM ----

#[test]
fn only_a_stopped_vm_is_asleep() {
    let i = parse_list(LIMA_LIST, VM).unwrap().unwrap();
    assert!(i.asleep() && !i.running());
    for status in ["Running", "Broken", "Starting"] {
        let i = parse_list(&LIMA_LIST.replace("Stopped", status), VM)
            .unwrap()
            .unwrap();
        assert!(!i.asleep(), "{status}");
    }
}

#[test]
fn ensure_awake_leaves_a_sleeping_vm_asleep() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    // Running and current: one request, no limactl.
    let mut said = Said::default();
    assert_eq!(
        b.ensure_awake(Policy::Lenient, &mut said.f())
            .unwrap()
            .unwrap()
            .build_id,
        "b1"
    );
    assert!(lima.calls().is_empty() && said.0.is_empty());
    // Asleep: one `limactl list`, nothing started, nothing said.
    lima.halt();
    lima.st().running = false;
    assert!(b.ensure_awake(Policy::Lenient, &mut said.f()).unwrap().is_none());
    assert_eq!(lima.calls(), ["list --json"]);
    assert!(said.0.is_empty() && !lima.st().running);
    // Absent: setup first. Broken: not asleep, so started like any command would.
    let absent = FakeLima::new(&lima_socket(d.path()));
    let e = bridge(d.path(), absent, "b1")
        .ensure_awake(Policy::Lenient, &mut |_| {})
        .unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    lima.st().status = Some("Broken");
    b.ensure_awake(Policy::Lenient, &mut said.f()).unwrap().unwrap();
    assert!(lima.calls().contains(&"start --tty=false propel-vm".to_owned()));
    // Awake on another build: the usual handshake (an idle one is upgraded).
    lima.st().status = None;
    lima.fake.state().build_id = Some("old".into());
    lima.st().installs_build = Some("b1".into());
    let h = b.ensure_awake(Policy::Lenient, &mut said.f()).unwrap().unwrap();
    assert_eq!(h.build_id, "b1");
    assert!(said.any("Upgrading"), "{:?}", said.0);
}

#[test]
fn a_vm_that_powers_off_while_a_command_waits_is_started_again() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::new(&lima_socket(d.path()));
    lima.fake.state().build_id = Some("b1".into());
    {
        let mut s = lima.st();
        s.exists = true;
        s.running = true;
    }
    let b = bridge(d.path(), lima.clone(), "b1");
    // Running, its daemon gone (shutting down for --idle-poweroff); then the VM is off.
    let l2 = lima.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        l2.st().running = false;
    });
    let mut said = Said::default();
    b.ensure(Policy::Strict, &mut said.f()).unwrap();
    t.join().unwrap();
    assert!(said.any("Waiting for the propel daemon"), "{:?}", said.0);
    assert!(said.any("Starting propel-vm"), "{:?}", said.0);
    let starts = lima.calls().iter().filter(|c| c.starts_with("start")).count();
    assert_eq!(starts, 1);
}

/// What Lima 2.3.1's host agent logged (macOS 26.4, shortened) as a VM that powered itself off ended in
/// an error: the state change, and from then on this every 30 s.
const VZ_ERROR_LOG: &str = r#"{"level":"debug","msg":"Time sync: drift 1ms within threshold","time":"2026-12-19T01:47:32+01:00"}
{"level":"debug","msg":"[VZ] - vm state change: `VirtualMachineStateError`","time":"2026-12-19T01:47:41+01:00"}
{"error":"rpc error: code = Unavailable desc = error reading from server: EOF","level":"warning","msg":"guest agent events closed unexpectedly","time":"2026-12-19T01:47:41+01:00"}
"#;

/// `lima`'s VM ends in an error: no daemon, its host agent left, listed as `Running` all the same.
fn end_unnoticed(b: &Bridge, lima: &FakeLima) {
    lima.halt();
    let dir = b.lima_home.join(VM);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ha.pid"), "123\n").unwrap();
    std::fs::write(dir.join("ha.stderr.log"), VZ_ERROR_LOG).unwrap();
}

#[test]
fn a_vm_that_ended_unnoticed_is_told_from_a_running_one() {
    let d = tempfile::tempdir().unwrap();
    assert!(!ended_unnoticed(d.path()));
    std::fs::write(d.path().join("ha.stderr.log"), VZ_ERROR_LOG).unwrap();
    assert!(!ended_unnoticed(d.path()), "its host agent is gone: Lima knows");
    std::fs::write(d.path().join("ha.pid"), "123\n").unwrap();
    assert!(ended_unnoticed(d.path()));
    let running = VZ_ERROR_LOG.replace("`VirtualMachineStateError`", "running");
    std::fs::write(d.path().join("ha.stderr.log"), running).unwrap();
    assert!(!ended_unnoticed(d.path()));
}

#[test]
fn a_vm_that_ended_unnoticed_is_started_again() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    end_unnoticed(&b, &lima);
    // Nothing can run in it: `ls` and `kill` leave it alone, and `vm status` says it is stopped.
    assert!(b.ensure_awake(Policy::Lenient, &mut |_| {}).unwrap().is_none());
    let s = b.status().unwrap();
    assert!(s.status == "stopped" && s.daemon_error.is_none(), "{s:?}");
    assert!(
        lima.calls().iter().all(|c| c == "list --json"),
        "{:?}",
        lima.calls()
    );
    // Anything else starts it, with no wait for a daemon that can't answer.
    let mut said = Said::default();
    b.ensure(Policy::Strict, &mut said.f()).unwrap();
    assert!(
        said.any("Starting propel-vm") && !said.any("Waiting"),
        "{:?}",
        said.0
    );
    let changes: Vec<String> = lima.calls().into_iter().filter(|c| c != "list --json").collect();
    assert_eq!(changes, ["stop --force propel-vm", "start --tty=false propel-vm"]);
}

#[test]
fn stopping_a_vm_that_ended_unnoticed_ends_its_host_agent() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    end_unnoticed(&b, &lima);
    assert!(!b.machine().unwrap().unwrap().running);
    b.reap_vm().unwrap();
    assert!(lima.calls().contains(&"stop --force propel-vm".to_owned()));
}

#[test]
fn a_vm_that_ends_unnoticed_while_a_command_waits_is_started_again() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    let b = bridge(d.path(), lima.clone(), "b1");
    lima.halt();
    let (b2, l2) = (b.clone(), lima.clone());
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        end_unnoticed(&b2, &l2);
    });
    let mut said = Said::default();
    b.ensure(Policy::Strict, &mut said.f()).unwrap();
    t.join().unwrap();
    assert!(
        said.any("Waiting") && said.any("Starting propel-vm"),
        "{:?}",
        said.0
    );
}

// ---- a daemon systemd gave up on ----

/// What `DIAGNOSE_SCRIPT` printed in a Lima VM whose upgrade restart crash-looped (systemd 255,
/// Ubuntu 24.04): both units failed, the service's last lines behind the mark.
const CRASHED: &str = "Id=propel.service
ActiveState=failed
Result=start-limit-hit

Id=propel.socket
ActiveState=failed
Result=service-start-limit-hit
--- journal
propel-engine serve: env_unsupported: 2 MiB hugepages are required on Apple nested KVM (only 1111 2 MiB pages could be freed of the 2112 one snapshot + one instance need)
propel.service: Main process exited, code=exited, status=8/n/a
propel.service: Start request repeated too quickly.
";

#[test]
fn diagnoses_parse_failed_units_and_the_journal() {
    let (units, journal) = parse_diagnosis(CRASHED);
    assert_eq!(
        units,
        [
            UnitState {
                id: "propel.service".into(),
                active: "failed".into(),
                result: "start-limit-hit".into()
            },
            UnitState {
                id: "propel.socket".into(),
                active: "failed".into(),
                result: "service-start-limit-hit".into()
            }
        ]
    );
    assert_eq!(journal.len(), 3);
    let m = failure_message(&units, &journal).unwrap();
    assert!(
        m.starts_with(
            "propel.service failed (start-limit-hit), propel.socket failed (service-start-limit-hit) in propel-vm; its last log lines:\n    propel-engine serve: env_unsupported"
        ),
        "{m}"
    );
    assert!(
        m.ends_with("\n    propel.service: Start request repeated too quickly."),
        "{m}"
    );
    // Starting up, restarting, or socket-activated and idle: not failed (keep waiting).
    let (units, journal) = parse_diagnosis(
        "Id=propel.service\nActiveState=activating\nResult=success\n\nId=propel.socket\nActiveState=active\nResult=success\n",
    );
    assert_eq!(units.len(), 2);
    assert!(journal.is_empty());
    assert_eq!(failure_message(&units, &journal), None);
    // A failed unit that logged nothing still says so; unparseable text is no failure.
    let only = [UnitState {
        id: "propel.service".into(),
        active: "failed".into(),
        result: "exit-code".into(),
    }];
    assert_eq!(
        failure_message(&only, &[]).unwrap(),
        "propel.service failed (exit-code) in propel-vm; it logged nothing"
    );
    // The service failed, but its socket still listens: the next connection starts it again
    // (keep waiting; if systemd gave up on it, that fails the socket too).
    let listening = [
        only[0].clone(),
        UnitState {
            id: "propel.socket".into(),
            active: "active".into(),
            result: "success".into(),
        },
    ];
    assert_eq!(failure_message(&listening, &[]), None);
    assert_eq!(parse_diagnosis("garbage\n"), (vec![], vec![]));
    assert!(DIAGNOSE_SCRIPT.contains(JOURNAL_MARK));
}

/// A crash-looped daemon (exit 8 five times, `start-limit-hit`) never answers: the wait asks
/// systemd after `diagnose` and ends with its log, instead of polling for `ready` (120 s).
#[test]
fn a_failed_daemon_ends_the_wait_with_its_journal() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "b1");
    lima.crash(&[
        "propel-engine serve: only 1111 2 MiB pages could be freed",
        "status=8/n/a",
    ]);
    let mut b = bridge(d.path(), lima.clone(), "b1");
    b.timing.ready = Duration::from_secs(60);
    b.timing.diagnose = Duration::from_millis(50);
    let t = Instant::now();
    let e = b.ensure(Policy::Strict, &mut |_| {}).unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    let m = e.to_string();
    assert!(m.contains("propel.service failed (start-limit-hit)"), "{m}");
    assert!(m.contains("only 1111 2 MiB pages could be freed"), "{m}");
    assert!(m.contains("propel-engine vm upgrade --force"), "{m}");
    let diag = format!("shell --workdir / propel-vm sudo sh -c {DIAGNOSE_SCRIPT}");
    assert_eq!(lima.calls().iter().filter(|c| **c == diag).count(), 1);
    assert_eq!(
        b.failed_daemon().as_deref().map(|m| m.contains("status=8")),
        Some(true)
    );

    // One that is only slow is asked again every `diagnose`, and waited for.
    lima.st().crashed = false;
    let l2 = lima.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        l2.serve();
    });
    b.ensure(Policy::Strict, &mut |_| {}).unwrap();
    t.join().unwrap();
    assert!(lima.calls().iter().filter(|c| **c == diag).count() >= 3);
    assert_eq!(b.failed_daemon(), None);
    // A VM that can't be asked (stopped meanwhile): no diagnosis.
    lima.st().running = false;
    assert_eq!(b.failed_daemon(), None);
}

/// The install script resets the failed units and restarts the daemon: an upgrade repairs a
/// crash-looped one.
#[test]
fn an_upgrade_repairs_a_crashed_daemon() {
    let d = tempfile::tempdir().unwrap();
    let lima = FakeLima::running(&lima_socket(d.path()), "old");
    lima.st().installs_build = Some("b1".into());
    lima.crash(&["exit 8"]);
    let b = bridge(d.path(), lima.clone(), "b1");
    let mut said = Said::default();
    let h = b.upgrade(&mut said.f()).unwrap();
    assert_eq!(h.build_id, "b1");
    assert!(!lima.st().crashed);
    assert!(said.any("✓ The daemon in propel-vm runs build b1"));
    assert_eq!(
        upgrading(Some("a"), "b"),
        "Upgrading the propel daemon in propel-vm (build a → b)…"
    );
    assert_eq!(
        upgrading(None, "b"),
        "Reinstalling the propel daemon in propel-vm (build b)…"
    );
}

/// `systemctl reset-failed` fails for a unit that isn't loaded (a fresh VM, an older systemd):
/// `|| true`, so `set -e` never stops the install before the restart.
#[test]
fn the_install_script_survives_a_failing_reset_failed() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::create_dir_all(dir.join("etc")).unwrap();
    std::fs::write(unit_in(dir), "").unwrap();
    std::fs::write(dir.join("propel.new"), "#!/bin/sh\nexit 0\n").unwrap();
    let log = dir.join("log");
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "systemctl() {{ echo \"systemctl $*\" >> {log}; [ \"$1\" != reset-failed ]; }}; {}",
            moved(dir, INSTALL_SCRIPT),
            log = log.display()
        ))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(
        log.contains("systemctl reset-failed propel.socket propel.service\n"),
        "{log}"
    );
    assert!(log.ends_with("systemctl restart propel.service\n"), "{log}");
}
