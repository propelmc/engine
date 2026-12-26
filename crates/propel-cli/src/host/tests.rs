//! `doctor`, `setup` and `serve`'s backing guard, driven in-process against a fake host: the
//! golden `PROPEL_FAKE_PROBE` files, a temp `$PROPEL_HOME` and sysroot, a recording runner, a
//! transport that refuses the network, and a provider that installs stand-in assets.

use crate::ctx::{Ctx, HostSnapshot, Platform, ProbeDepth, load_fake_probe};
use crate::testkit::{FakeProvider, payload};
use propel_core::assets::download::{HttpResponse, Transport};
use propel_core::assets::{AssetStore, GuestPayload};
use propel_core::macos::MacFacts;
use propel_core::probe::{HostFacts, KvmAccess, KvmFacts};
use propel_core::setup::Runner;
#[cfg(unix)]
use propel_core::setup::UDEV_RULE_PATH;
use propel_core::{PropelError, Result};
use propel_proto::{ErrorBody, ErrorCode};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../propel-core/tests/golden/fake-probe"
);

fn golden(name: &str) -> HostSnapshot {
    load_fake_probe(&Path::new(GOLDEN).join(name)).unwrap()
}

fn linux(name: &str) -> HostFacts {
    match golden(name) {
        HostSnapshot::Linux(f) => *f,
        HostSnapshot::Macos(_) | HostSnapshot::Windows(_) => unreachable!(),
    }
}

fn mac(chip: &str, os: &str) -> HostSnapshot {
    HostSnapshot::Macos(MacFacts {
        chip: Some(chip.into()),
        macos_version: Some(os.into()),
    })
}

#[derive(Clone, Default)]
struct Rec(Arc<Mutex<Vec<String>>>);
impl Rec {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}
impl Runner for Rec {
    fn run(&self, argv: &[&str]) -> Result<()> {
        self.0.lock().unwrap().push(argv.join(" "));
        Ok(())
    }
}

/// Answers every request 404 (not retryable, so a test fails fast instead of backing off).
struct NoNetwork;
impl Transport for NoNetwork {
    fn get(&self, _: &str, _: &[(&str, &str)]) -> std::io::Result<HttpResponse> {
        Ok(HttpResponse {
            status: 404,
            headers: vec![],
            body: Box::new(std::io::empty()),
        })
    }
}

fn stub_payload() -> Result<GuestPayload> {
    Err(PropelError::EnvUnsupported {
        message: "dev build without guest init".into(),
        remedy: Some("use `cargo xtask dist`".into()),
    })
}

struct Host {
    dir: tempfile::TempDir,
    probe: HostSnapshot,
    root: bool,
    payload: fn() -> Result<GuestPayload>,
    runner: Rec,
    provider: FakeProvider,
}

struct Run {
    code: u8,
    out: String,
    err: String,
}

impl Host {
    fn new(probe: HostSnapshot) -> Host {
        let dir = crate::testkit::short_dir();
        // The binary setup runs as (`Ctx::for_tests`): a system binary, writable by root alone.
        let bin = dir.path().join("sys/usr/local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("propel-engine"), "propel").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [bin.clone(), bin.join("propel-engine")] {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        Host {
            dir,
            probe,
            root: true,
            payload,
            runner: Rec::default(),
            provider: FakeProvider::default(),
        }
    }
    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }
    fn sysroot(&self) -> PathBuf {
        self.dir.path().join("sys")
    }
    fn installs(&self) -> usize {
        self.provider.0.load(Ordering::SeqCst)
    }
    fn ctx(&self) -> Ctx {
        Ctx {
            fake_probe: Some(self.probe.clone()),
            runner: std::sync::Arc::new(self.runner.clone()),
            transport: Arc::new(NoNetwork),
            is_root: self.root,
            sudo_user: Some("dev".into()),
            payload: self.payload,
            provider: Some(Box::new(self.provider.clone())),
            platform: match self.probe {
                HostSnapshot::Macos(_) => Platform::Mac,
                HostSnapshot::Linux(_) | HostSnapshot::Windows(_) => Platform::Linux,
            },
            autostart: crate::mac::installed(&self.home()),
            ..Ctx::for_tests(self.dir.path())
        }
    }
    fn run(&self, args: &[&str]) -> Run {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let argv = std::iter::once("propel-engine").chain(args.iter().copied());
        let code = crate::run_with(argv, || Ok(self.ctx()), &mut out, &mut err);
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }
}

fn json(s: &str) -> Value {
    serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {s}"))
}

fn err_body(r: &Run) -> ErrorBody {
    serde_json::from_str(r.err.trim()).unwrap_or_else(|e| panic!("not an error body ({e}): {}", r.err))
}

// ---- doctor ----

#[test]
fn doctor_on_a_ready_azure_runner() {
    let mut h = Host::new(golden("azure-hyperv-nested.json"));
    // Assets are missing until setup runs: that's the one failure.
    let r = h.run(&["doctor"]);
    assert_eq!(r.code, 8, "{}", r.err);
    assert!(r.out.contains("✗ Runtime assets"), "{}", r.out);
    assert!(r.out.contains("hint: sudo propel-engine setup"), "{}", r.out);
    // A fresh runner reports ignored MSRs: a warning, with the same fix.
    assert!(
        r.out.contains(
            "! KVM MSR reports        on: nested KVM logs two per restore, and once they fill the console each one slows later restores\n                         hint: sudo propel-engine setup\n"
        ),
        "{}",
        r.out
    );
    assert!(
        r.out
            .ends_with("1 problem: run the hints above, then propel-engine doctor again.\n"),
        "{}",
        r.out
    );
    assert_eq!(
        r.err,
        "error[env_unsupported]: Runtime assets: not installed; sudo propel-engine setup\n"
    );

    assert_eq!(h.run(&["setup", "--ci"]).code, 0);
    // What the real probe reads once setup turned the reports off.
    if let HostSnapshot::Linux(f) = &mut h.probe {
        f.kvm_report_ignored_msrs = Some(false);
    }
    let r = h.run(&["doctor"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let want = "\
propel-engine VERSION · Linux x86_64 · AMD EPYC 7763 64-Core Processor · hyperv-nested

✓ KVM                    /dev/kvm is usable (API 12)
✓ Environment            nested under Hyper-V
✓ Hyper-V TLB flush      Hyper-V flushes guest TLBs by hypercall: 4 KiB copy-on-write memory (file-4k) is refused here
✓ Hugepages              2112 pages (4.1 GiB) free at peak; restored to 0
✓ userfaultfd            available
✓ Transparent hugepages  madvise
✓ KVM MSR reports        off
✓ Memory backing         hugetlb-2m
"
    .replace("VERSION", env!("CARGO_PKG_VERSION"));
    assert!(r.out.starts_with(&want), "{}", r.out);
    assert!(
        r.out
            .contains("✓ Runtime assets         installed: Firecracker 1.18.0"),
        "{}",
        r.out
    );
    assert!(
        r.out
            .ends_with("\n\nReady: this host can run Propel (memory backing: hugetlb-2m).\n"),
        "{}",
        r.out
    );
    assert!(!r.out.contains("CPUID"), "details only with -v");

    let v = h.run(&["doctor", "-v"]);
    assert!(
        v.out.contains(
            "                         CPUID 0x40000004 EAX=0x140c2c, bit 2 (remote TLB flush recommended) = 1"
        ),
        "{}",
        v.out
    );
    assert!(
        v.out
            .contains("CPUID hypervisor \"Microsoft Hv\", DMI \"Microsoft Corporation\"")
    );
    assert!(
        v.out.contains(
            "✓ KVM MSR reports        off\n                         /sys/module/kvm/parameters/report_ignored_msrs = N\n"
        ),
        "{}",
        v.out
    );
    assert_eq!(h.run(&["-q", "doctor"]).out, "");
}

#[test]
fn doctor_json_is_the_report() {
    let h = Host::new(golden("azure-hyperv-nested.json"));
    let r = h.run(&["doctor", "--json"]);
    assert_eq!(r.code, 8);
    let v = json(&r.out);
    assert_eq!(v["schema"], "propel.doctor/v1");
    assert_eq!(v["ok"], false);
    assert_eq!(v["host"]["env"], "hyperv-nested");
    assert_eq!(v["host"]["hyperv_remote_tlb_flush"], true);
    assert_eq!(v["memory_backing"]["mode"], "hugetlb-2m");
    assert_eq!(v["assets"]["state"], "missing");
    assert_eq!(v["assets"]["provider"], "local-build");
    assert!(v["assets"]["expected"].as_str().unwrap().starts_with("sha256:"));
    assert_eq!(v["facts"]["cpuid"]["hyperv_recommendations_eax"], 0x140c2c);
    let body = err_body(&r);
    assert_eq!(body.error.code, ErrorCode::EnvUnsupported);
    assert_eq!(body.error.details.unwrap()["remedy"], "sudo propel-engine setup");
}

#[test]
fn doctor_on_kvm_and_apple_vz_hosts() {
    let mut aws = Host::new(golden("aws-kvm-nested.json"));
    aws.payload = stub_payload;
    let r = aws.run(&["doctor"]);
    assert_eq!(r.code, 0, "a dev build is a warning, not a failure: {}", r.out);
    assert!(r.out.contains("· kvm-nested"));
    assert!(!r.out.contains("Hyper-V"));
    assert!(r.out.contains("! Runtime assets"));
    assert!(r.out.contains("hint: cargo xtask dist"));

    assert!(r.out.contains("! KVM MSR reports"), "{}", r.out);

    let r = Host::new(golden("apple-vz-nested.json")).run(&["doctor"]);
    assert!(r.out.contains("Linux aarch64 · apple-vz-nested"), "{}", r.out);
    assert!(r.out.contains("✓ Transparent hugepages  always"), "{}", r.out);
    assert!(
        !r.out.contains("KVM MSR reports"),
        "an x86 KVM parameter: {}",
        r.out
    );
}

#[test]
fn doctor_unprivileged_and_without_kvm() {
    let mut f = linux("aws-kvm-nested.json");
    f.is_root = false;
    f.kvm = KvmFacts {
        access: KvmAccess::PermissionDenied,
        api_version: None,
        missing_extensions: vec![],
    };
    f.hugetlb.trial = None;
    let mut h = Host::new(HostSnapshot::Linux(Box::new(f.clone())));
    h.root = false;
    let r = h.run(&["doctor"]);
    assert!(r.out.contains("! KVM"), "{}", r.out);
    assert!(r.out.contains("hint: sudo propel-engine doctor"));
    assert!(r.out.contains("– Hugepages"));

    f.kvm = KvmFacts::missing();
    f.is_root = true;
    // No KVM: Firecracker can't run, gVisor is the backend; its runtime isn't installed yet.
    let r = Host::new(HostSnapshot::Linux(Box::new(f))).run(&["doctor", "--json"]);
    assert_eq!(r.code, 8);
    let v = json(&r.out);
    assert_eq!(v["backend"], "gvisor");
    assert_eq!(v["checks"][0]["status"], "warn");
    assert!(
        v["checks"][0]["summary"]
            .as_str()
            .unwrap()
            .contains("Firecracker can't run here"),
        "{v}"
    );
    assert_eq!(v["checks"][1]["status"], "pass");
    assert!(err_body(&r).error.message.contains("Runtime assets"), "{}", r.err);
}

#[test]
fn doctor_on_macs() {
    // Not set up yet, wherever these tests run (a Mac that is a VM itself has no Hypervisor.framework).
    let r = Host::new(mac("Apple M3 Pro", "15.3.1")).run(&["doctor"]);
    assert_eq!(r.code, 8, "{}", r.err);
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        a => a,
    };
    assert!(
        r.out.starts_with(&format!(
            "propel-engine {} · macOS {arch} · Apple M3 Pro\n\n",
            env!("CARGO_PKG_VERSION")
        )) && r.out.contains("✗ Runtime assets")
            && r.out.contains("hint: propel-engine setup"),
        "{}",
        r.out
    );
    for (chip, os, says) in UNFIT {
        let r = Host::new(mac(chip, os)).run(&["doctor"]);
        assert_eq!(r.code, 8);
        assert!(r.out.contains(says), "{chip} {os}: {}", r.out);
    }
}

/// A `PROPEL_BACKEND` left over from another system is one failed check, not the end of the report.
#[test]
fn doctor_reports_a_backend_this_system_hasnt_got() {
    for (host, backend, says) in [
        (mac("Apple M3 Pro", "15.3.1"), "gvisor", "need Linux"),
        (mac("Apple M3 Pro", "15.3.1"), "firecracker", "need Linux"),
        (golden("azure-hyperv-nested.json"), "hvf", "needs macOS"),
    ] {
        let h = Host::new(host);
        let r = h.run(&["doctor", "--json", "--backend", backend]);
        assert_eq!(r.code, 8, "{backend}: {}", r.err);
        let v = json(&r.out);
        let checks = v["checks"].as_array().unwrap();
        assert!(checks.len() > 3 && v["ok"] == false, "{}", r.out);
        let asked = checks.iter().find(|c| c["id"] == "backend_asked").unwrap();
        assert_eq!(asked["status"], "fail");
        assert!(asked["summary"].as_str().unwrap().contains(says), "{asked}");
        assert!(
            asked["fix"].as_str().unwrap().starts_with("leave --backend out"),
            "{asked}"
        );
        let without = json(&h.run(&["doctor", "--json"]).out);
        assert_eq!(without["checks"].as_array().unwrap().len(), checks.len() - 1);
    }
}

/// Macs that can't run Propel, and what they are told that it needs.
const UNFIT: [(&str, &str, &str); 3] = [
    ("Intel(R) Core(TM) i9", "15.0", "needs Apple silicon"),
    ("Apple M1", "14.7", "needs macOS 15"),
    ("Apple M1", "?", "needs macOS 15"),
];

// ---- setup ----

#[cfg(unix)]
#[test]
fn setup_installs_then_reruns_without_downloading() {
    let h = Host::new(golden("azure-hyperv-nested.json"));
    let r = h.run(&["setup", "--ci", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.err, "", "--json keeps progress off stderr");
    let v = json(&r.out);
    assert_eq!(v["schema"], "propel.setup/v1");
    assert_eq!(v["fresh"], true);
    assert_eq!(v["provider"], "local-build");
    assert_eq!(v["arch"], "x86_64");
    assert_eq!(v["downloads"]["downloads"], 4);
    assert_eq!(v["system"]["group"], "created");
    assert_eq!(v["system"]["member_added"], "dev");
    assert_eq!(v["system"]["udev_rule"], "created");
    assert_eq!(v["system"]["units"], "created");
    let hash = v["assets_hash"].as_str().unwrap().to_owned();
    assert_eq!(h.installs(), 1);
    assert_eq!(
        h.runner.take(),
        [
            "groupadd -f --system propel",
            "usermod -aG propel dev",
            "udevadm control --reload-rules",
            "udevadm trigger --name-match=kvm",
            "udevadm settle",
            "systemctl daemon-reload",
            "systemctl enable --now propel.socket",
            // The daemon asked which build it runs, never woken (no answer: not running).
            "systemctl show -p ActiveState --value propel.service",
        ]
    );
    assert!(h.sysroot().join(UDEV_RULE_PATH).is_file());
    let record = json(&std::fs::read_to_string(h.home().join("runtime/assets.lock.json")).unwrap());
    assert_eq!(record["assets_hash"], hash.as_str());

    // The group now exists with the member in it, and the socket listens (setup's own
    // groupadd/usermod/systemctl, simulated).
    std::fs::create_dir_all(h.sysroot().join("etc")).unwrap();
    std::fs::write(h.sysroot().join("etc/group"), "root:x:0:\npropel:x:990:dev\n").unwrap();
    let wants = h.sysroot().join(propel_core::setup::SOCKET_WANTS_PATH);
    std::fs::create_dir_all(wants.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("../propel.socket", &wants).unwrap();
    let sock = h
        .sysroot()
        .join(propel_core::setup::DAEMON_SOCKET.trim_start_matches('/'));
    std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
    std::fs::write(&sock, "").unwrap();
    let r = h.run(&["setup", "--ci", "--json"]);
    let v = json(&r.out);
    assert_eq!(v["fresh"], false);
    assert_eq!(
        v["downloads"],
        serde_json::json!({"downloads": 0, "bytes": 0, "cached": 0})
    );
    assert_eq!(v["assets_hash"], hash.as_str());
    assert_eq!(v["provider"], "local-build");
    assert_eq!(v["system"]["group"], "unchanged");
    assert_eq!(v["system"]["member_added"], Value::Null);
    assert_eq!(v["system"]["socket_started"], false);
    assert_eq!(h.installs(), 1, "no second install");
    assert_eq!(
        h.runner.take(),
        ["systemctl show -p ActiveState --value propel.service"],
        "nothing reloads when nothing changed: the daemon is only asked which build it runs"
    );

    // A vanished rootfs, or --force, reinstalls.
    std::fs::remove_file(record["rootfs"]["path"].as_str().unwrap()).unwrap();
    assert_eq!(json(&h.run(&["setup", "--json"]).out)["fresh"], true);
    assert_eq!(json(&h.run(&["setup", "--force", "--json"]).out)["fresh"], true);
    assert_eq!(h.installs(), 3);
}

#[test]
fn setup_human_output() {
    let h = Host::new(golden("azure-hyperv-nested.json"));
    let r = h.run(&["setup", "--ci"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with(&format!(
            "propel-engine {} · Linux x86_64 · AMD EPYC 7763 64-Core Processor · hyperv-nested\n\n✓ Backend         Firecracker microVMs\n✓ Runtime assets  installed in ",
            env!("CARGO_PKG_VERSION")
        )),
        "{}",
        r.out
    );
    assert!(r.out.contains("(4 downloads, 3 MiB)"), "{}", r.out);
    assert!(r.out.contains(
        "✓ propel group    created; added dev (log out and back in to use propel-engine without sudo)"
    ));
    assert!(
        r.out
            .contains("✓ KVM access      udev rule installed (every user can open /dev/kvm)")
    );
    assert!(
        r.out
            .contains("✓ Daemon          systemd units installed; propel.socket enabled and listening"),
        "{}",
        r.out
    );
    assert!(r.out.contains("\n\nSetup complete in "), "{}", r.out);
    assert!(r.out.ends_with("s  next: propel-engine doctor\n"), "{}", r.out);
    assert_eq!(
        r.err,
        "· Installing runtime assets (Firecracker 1.18.0, kernel 6.1.155, Temurin 25.0.5.1+2, DejaVu 2.37, debian:trixie-slim)…\n\
         · Downloading the fakes…\n"
    );

    std::fs::create_dir_all(h.sysroot().join("etc")).unwrap();
    std::fs::write(h.sysroot().join("etc/group"), "propel:x:990:\n").unwrap();
    let r = h.run(&["setup", "-v"]);
    assert!(
        r.out
            .contains("✓ Runtime assets  already installed — Firecracker 1.18.0"),
        "{}",
        r.out
    );
    assert!(r.out.contains("✓ propel group    exists; added dev"), "{}", r.out);
    assert!(!r.out.contains("KVM access"), "no udev rule without --ci");
    assert!(
        r.out
            .contains("✓ Daemon          systemd units already in place; propel.socket "),
        "{}",
        r.out
    );
    assert!(r.out.contains("assets_hash sha256:"), "{}", r.out);
    assert!(r.out.contains("rootfs      "), "{}", r.out);
    assert_eq!(r.err, "");

    std::fs::write(h.sysroot().join("etc/group"), "propel:x:990:dev\n").unwrap();
    let r = h.run(&["setup"]);
    assert!(r.out.contains("✓ propel group    already in place"), "{}", r.out);
    assert_eq!(h.run(&["-q", "setup"]).out, "");
}

/// Run as a binary in a user's directory, setup installs a root-owned copy for the unit; a new
/// build of it reaches a busy daemon only on its next restart.
#[test]
fn setup_from_a_users_binary_installs_a_root_owned_copy() {
    let h = Host::new(golden("azure-hyperv-nested.json"));
    let exe = std::path::PathBuf::from("/home/u/bin/propel-engine");
    let file = h.sysroot().join("home/u/bin/propel-engine");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "propel").unwrap();
    let ctx = || {
        Ok(Ctx {
            exe: exe.clone(),
            ..h.ctx()
        })
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::run_with(["propel", "setup"], ctx, &mut out, &mut err);
    let out = String::from_utf8(out).unwrap();
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    assert!(
        out.contains("✓ Daemon binary   root-owned copy installed at /usr/local/lib/propel/propel-engine\n"),
        "{out}"
    );
    let unit = std::fs::read_to_string(h.sysroot().join(propel_core::setup::SERVICE_PATH)).unwrap();
    assert!(
        unit.contains("ExecStart=/usr/local/lib/propel/propel-engine serve\n"),
        "{unit}"
    );
    assert_eq!(
        std::fs::read(h.sysroot().join("usr/local/lib/propel/propel-engine")).unwrap(),
        b"propel"
    );

    // A new build while the daemon runs an instance: copied, never restarted under it.
    let d = crate::testkit::Daemon::start();
    d.fake.state().instances = vec![propel_core::daemon::fake::instance(1, None, "snp")];
    std::fs::write(&file, "propel 2").unwrap();
    h.runner.take();
    let ctx = || {
        Ok(Ctx {
            exe: exe.clone(),
            run_dir: d.ctx().run_dir,
            local_http: d.ctx().local_http,
            api_token: d.ctx().api_token,
            ..h.ctx()
        })
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::run_with(["propel", "setup"], ctx, &mut out, &mut err);
    let out = String::from_utf8(out).unwrap();
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    assert!(
        out.contains("root-owned copy updated at /usr/local/lib/propel/propel-engine\n")
            && out.contains("✓ Restart         pending: the daemon is busy"),
        "{out}"
    );
    assert!(
        !h.runner.take().iter().any(|l| l.contains("try-restart")),
        "never restarted under its instance"
    );
    assert_eq!(
        std::fs::read(h.sysroot().join("usr/local/lib/propel/propel-engine")).unwrap(),
        b"propel 2"
    );
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        crate::run_with(["propel", "--json", "setup"], ctx, &mut out, &mut err),
        0
    );
    let r = json(&String::from_utf8(out).unwrap());
    assert_eq!(
        (&r["system"]["daemon_copy"], &r["system"]["restart_pending"]),
        (&Value::from("unchanged"), &Value::from(true)),
        "nothing changed, but the busy daemon still runs another build"
    );
    assert!(
        !h.runner.take().iter().any(|l| l.contains("try-restart")),
        "still never restarted under its instance"
    );
}

#[test]
fn setup_turns_kvm_msr_reports_off_and_persists_it() {
    use propel_core::setup::{KVM_MODPROBE_CONF, KVM_MODPROBE_PATH, KVM_REPORT_IGNORED_MSRS};
    let h = Host::new(golden("azure-hyperv-nested.json"));
    let param = h.sysroot().join(KVM_REPORT_IGNORED_MSRS);
    let conf = h.sysroot().join(KVM_MODPROBE_PATH);
    std::fs::create_dir_all(param.parent().unwrap()).unwrap();
    std::fs::write(&param, "Y\n").unwrap();
    // Plain `setup`, not only `--ci`.
    let r = h.run(&["setup"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains(
            "✓ KVM MSR reports  turned off; modprobe.d option installed (keeps restores off a busy console)"
        ),
        "{}",
        r.out
    );
    assert_eq!(std::fs::read_to_string(&param).unwrap(), "N\n");
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), KVM_MODPROBE_CONF);

    let v = json(&h.run(&["setup", "--ci", "--json"]).out);
    assert_eq!(
        v["system"]["kvm_msr_reports"],
        serde_json::json!({"runtime": "unchanged", "persisted": "unchanged"})
    );
    let r = h.run(&["setup"]);
    assert!(
        r.out.contains(
            "✓ KVM MSR reports  already off; modprobe.d option already in place (keeps restores off a busy console)"
        ),
        "{}",
        r.out
    );

    // A reboot turned them back on; the option is already there.
    std::fs::write(&param, "Y\n").unwrap();
    let r = h.run(&["setup"]);
    assert!(
        r.out
            .contains("✓ KVM MSR reports  turned off; modprobe.d option already in place"),
        "{}",
        r.out
    );
    std::fs::write(&conf, "options kvm report_ignored_msrs=1\n").unwrap();
    let r = h.run(&["setup"]);
    assert!(
        r.out
            .contains("✓ KVM MSR reports  already off; modprobe.d option updated"),
        "{}",
        r.out
    );
}

/// Without the KVM parameter there is nothing to turn off, and no row.
#[test]
fn setup_without_the_kvm_msr_parameter_has_no_msr_row() {
    let h = Host::new(golden("azure-hyperv-nested.json"));
    let r = h.run(&["setup", "--ci"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(!r.out.contains("KVM MSR reports"), "{}", r.out);
    assert_eq!(
        json(&h.run(&["setup", "--json"]).out)["system"]["kvm_msr_reports"],
        Value::Null
    );
}

#[test]
fn setup_refusals() {
    let mut h = Host::new(golden("azure-hyperv-nested.json"));
    h.root = false;
    let r = h.run(&["setup", "--ci"]);
    assert_eq!(r.code, 8);
    assert_eq!(
        r.err,
        format!(
            "error[env_unsupported]: propel-engine setup installs into {} and /etc, so it needs root; sudo propel-engine setup --ci\n",
            h.home().display()
        )
    );
    assert!(h.run(&["setup"]).err.ends_with("; sudo propel-engine setup\n"));

    let mut h = Host::new(golden("azure-hyperv-nested.json"));
    h.payload = stub_payload;
    let r = h.run(&["setup", "--ci"]);
    assert_eq!(r.code, 8);
    assert_eq!(
        r.err,
        "error[env_unsupported]: dev build without guest init; use `cargo xtask dist`\n"
    );
    assert_eq!(h.installs(), 0);
    assert!(h.runner.take().is_empty());

    let mut f = linux("aws-kvm-nested.json");
    f.kvm = KvmFacts::missing();
    let r = Host::new(HostSnapshot::Linux(Box::new(f.clone()))).run(&["setup", "--backend", "firecracker"]);
    assert_eq!(r.code, 8);
    assert!(
        r.err
            .contains("no /dev/kvm on this host; enable nested virtualization for this VM"),
        "{}",
        r.err
    );
    let mut arm = linux("apple-vz-nested.json");
    arm.kvm = KvmFacts::missing();
    let r = Host::new(HostSnapshot::Linux(Box::new(arm))).run(&["setup", "--backend", "firecracker"]);
    assert!(r.err.contains("gVisor backend"), "{}", r.err);

    let r =
        Host::new(golden("aws-kvm-nested.json")).run(&["setup", "--assets-lock", "/nonexistent/lock.toml"]);
    assert_ne!(r.code, 0);
    assert!(r.err.contains("/nonexistent/lock.toml"), "{}", r.err);
}

#[test]
fn setup_with_a_custom_lock_and_the_real_provider() {
    let h = Host::new(golden("aws-kvm-nested.json"));
    let lock = h.dir.path().join("lock.toml");
    std::fs::write(&lock, propel_core::assets::EMBEDDED_LOCK).unwrap();
    let mut ctx = h.ctx();
    ctx.provider = None;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let args = ["propel", "setup", "--assets-lock", lock.to_str().unwrap()];
    let code = crate::run_with(args, || Ok(ctx), &mut out, &mut err);
    let err = String::from_utf8(err).unwrap();
    // The local-build provider ran and hit the (refused) network: download_failed, exit 10.
    assert_eq!(code, 10, "{err}");
    assert!(err.contains("github.com/firecracker-microvm"), "{err}");
    assert!(err.contains("404"), "{err}");
}

/// A Mac that can't run Propel, or is asked for what only Linux has, is told so before anything is made
/// or downloaded.
#[test]
fn setup_refuses_a_mac_that_cant_run_it() {
    let refused = |host: HostSnapshot, args: &[&str], says: &str| {
        let mut h = Host::new(host);
        h.root = false;
        let r = h.run(&[&["setup"], args].concat());
        assert_eq!((r.code, h.installs()), (8, 0), "{args:?}: {}", r.err);
        assert!(r.err.contains(says), "{args:?}: {}", r.err);
        assert!(!h.home().exists(), "{args:?}");
    };
    for (chip, os, says) in UNFIT {
        refused(mac(chip, os), &["--json"], says);
    }
    for backend in ["firecracker", "gvisor"] {
        refused(
            mac("Apple M4", "26.1"),
            &["--backend", backend],
            "leave --backend out",
        );
    }
}

// ---- serve's backing guard (spec §6.2, IT-12) ----

#[test]
fn serve_refuses_file_4k_where_it_stalls() {
    for name in ["azure-hyperv-nested.json", "apple-vz-nested.json"] {
        let r = Host::new(golden(name)).run(&["serve", "--memory-backing", "file-4k"]);
        assert_eq!(r.code, 8, "{name}");
        assert!(r.err.starts_with("error[env_unsupported]: "), "{}", r.err);
        assert!(
            r.err.contains("--memory-backing file-4k is refused on"),
            "{}",
            r.err
        );
        assert!(r.err.contains("use --memory-backing auto"), "{}", r.err);
    }
    let r = Host::new(golden("apple-vz-nested.json")).run(&["serve", "--memory-backing", "uffd"]);
    assert_eq!(r.code, 8);
    // Where it is safe, the guard passes and serve moves on to the runtime assets.
    for (name, b) in [
        ("aws-kvm-nested.json", "file-4k"),
        ("azure-hyperv-nested.json", "hugetlb"),
        ("azure-hyperv-nested.json", "uffd"),
        ("azure-hyperv-nested.json", "auto"),
        ("bare-metal.json", "auto"),
        ("bare-metal.json", "uffd"),
    ] {
        let r = Host::new(golden(name)).run(&["serve", "--memory-backing", b]);
        assert!(r.err.contains("no runtime assets under"), "{name} {b}: {}", r.err);
    }
}

#[test]
fn serve_shares_snapshots_on_bare_metal_unless_a_pool_is_set_aside() {
    use propel_proto::api::MemoryBacking;
    let mode = |host: HostFacts, args: &[&str]| {
        let h = Host::new(HostSnapshot::Linux(Box::new(host)));
        decided(&h, args).1
    };
    let metal = || linux("bare-metal.json");
    assert_eq!(mode(metal(), &[]).mode, MemoryBacking::File4k);
    let set_aside = mode(metal(), &["--hugepages", "static"]);
    assert_ne!(set_aside.mode, MemoryBacking::File4k, "{}", set_aside.reason);
    assert!(
        set_aside.reason.contains("--hugepages static"),
        "{}",
        set_aside.reason
    );
    // Asked for, it is taken beside a pool too.
    let asked = ["--hugepages", "static", "--memory-backing", "file-4k"];
    assert_eq!(mode(metal(), &asked).mode, MemoryBacking::File4k);
    let old = HostFacts {
        thp_shmem: None,
        ..metal()
    };
    assert_ne!(mode(old, &[]).mode, MemoryBacking::File4k);
    // In a VM big copies stay.
    assert_ne!(
        mode(linux("aws-kvm-nested.json"), &[]).mode,
        MemoryBacking::File4k
    );
}

#[test]
fn serve_on_a_mac_runs_its_own_vms_or_says_what_is_missing() {
    let serve = |host: HostSnapshot, args: &[&str]| {
        let mut all = vec!["serve"];
        all.extend_from_slice(args);
        let mut h = Host::new(host);
        h.root = false;
        h.run(&all)
    };
    // What only a Linux host has, before anything else is looked at.
    for (args, code, says) in [
        (
            ["--backend", "firecracker"],
            8,
            "Firecracker and gVisor need Linux",
        ),
        (["--backend", "gvisor"], 8, "leave --backend out"),
        (
            ["--memory-backing", "file-4k"],
            2,
            "always maps its snapshot's file",
        ),
    ] {
        let r = serve(mac("Apple M3", "15.0"), &args);
        // The host may be a Mac that is itself a VM, which is said first.
        if !r.err.contains("runs no virtual machines") {
            assert_eq!(r.code, code, "{args:?}: {}", r.err);
            assert!(r.err.contains(says), "{args:?}: {}", r.err);
        }
    }
    for (chip, os, says) in UNFIT {
        let r = serve(mac(chip, os), &[]);
        assert_eq!(r.code, 8, "{chip} {os}");
        assert!(r.err.contains(says), "{chip} {os}: {}", r.err);
    }
    // An M1 will do: it goes on to the runtime assets, `--backend hvf` named or not.
    for args in [&[][..], &["--backend", "hvf"]] {
        let r = serve(mac("Apple M1", "15.0"), args);
        assert!(
            r.err.contains("no runtime assets under") || r.err.contains("runs no virtual machines"),
            "{}",
            r.err
        );
    }
    // And elsewhere there is no such backend.
    let r = serve(golden("aws-kvm-nested.json"), &["--backend", "hvf"]);
    assert_eq!(r.code, 8);
    assert!(r.err.contains("macOS"), "{}", r.err);
}

/// The whole of it on a Mac: set up, looked over and removed again, beside the VM that an earlier version
/// left.
#[cfg(target_os = "macos")]
#[test]
fn a_mac_is_set_up_looked_over_and_cleared() {
    let mut h = Host::new(mac("Apple M1", "15.0"));
    h.root = false;
    let set_up = || h.home().join("runtime/hvf.lock.json").is_file();
    let r = h.run(&["setup", "--json"]);
    if !propel_core::macos::hypervisor() {
        // Said before anything is downloaded.
        assert_eq!((r.code, h.installs(), set_up()), (8, 0, false), "{}", r.err);
        return;
    }
    assert_eq!(r.code, 0, "{}", r.err);
    let v = json(&r.out);
    assert_eq!(
        (&v["schema"], &v["backend"]),
        (&"propel.setup/v1".into(), &"hvf".into())
    );
    assert_eq!(
        (&v["fresh"], v.get("system"), v.get("old_vm")),
        (&true.into(), None, None)
    );
    assert!(set_up());
    // What is there stays, `--backend hvf` named or not.
    let r = h.run(&["setup", "--backend", "hvf"]);
    assert_eq!((r.code, h.installs()), (0, 1), "{}", r.err);
    assert!(
        r.out.contains("already installed") && r.out.contains("starts with the next command"),
        "{}",
        r.out
    );
    // `version` says which e2fsprogs it uses. (The pretended setup brings none.)
    let own = propel_core::tool::Source::find();
    let r = h.run(&["version"]);
    let row = own
        .as_ref()
        .map_or("none (`propel-engine setup".to_owned(), |s| s.to_string());
    assert!(r.out.contains(&format!("\n  e2fsprogs   {row}")), "{}", r.out);
    let v = json(&h.run(&["version", "--json"]).out);
    let dir = own.as_ref().map(|s| s.dir().display().to_string());
    assert_eq!(v["e2fsprogs"].as_str(), dir.as_deref());
    // Those that couldn't be had are tried again by `setup`, as nothing else is.
    let record = h.home().join("runtime/hvf.lock.json");
    let mut had = json(&std::fs::read_to_string(&record).unwrap());
    had["e2fsprogs"]["missing"] = "HTTP 404".into();
    std::fs::write(&record, had.to_string()).unwrap();
    let r = h.run(&["setup"]);
    assert_eq!((r.code, h.installs()), (0, 2), "{}", r.err);
    assert!(r.out.contains("✓ e2fsprogs "), "{}", r.out);
    if own.is_none() {
        return;
    }
    let r = h.run(&["doctor"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains("its daemon starts on demand") && !r.out.contains("Lima"),
        "{}",
        r.out
    );
    let old = h.home().join("lima/propel-vm");
    std::fs::create_dir_all(&old).unwrap();
    for cmd in ["setup", "doctor"] {
        let r = h.run(&[cmd]);
        assert_eq!(r.code, 0, "{}", r.err);
        // Each line of it under the first.
        let at = |what: &str| {
            let l = r.out.lines().find(|l| l.contains(what));
            let l = l.unwrap_or_else(|| panic!("{what}: {}", r.out));
            l[..l.find(what).unwrap()].chars().count()
        };
        let first = at("not used any more");
        for what in [
            "to stop it: ",
            "to save a world ",
            "to delete it, with every world ",
        ] {
            assert_eq!(at(what), first, "{}", r.out);
        }
    }
    let v = json(&h.run(&["setup", "--json"]).out);
    assert_eq!(v["old_vm"]["path"], old.display().to_string());
    assert_eq!(h.runner.take(), [""; 0], "nothing of the system is touched");

    // Uninstalled, its data stays until it is to go too; what isn't Propel's always does.
    let volume = h.home().join("volumes/vol_01JQ7Z0000000000000000000A");
    std::fs::create_dir_all(&volume).unwrap();
    std::fs::write(h.home().join("mine"), "").unwrap();
    let r = h.run(&["uninstall"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains("Kept the daemon's data") && !r.out.contains("sudo"),
        "{}",
        r.out
    );
    assert!(!set_up() && volume.is_dir());
    let r = h.run(&["uninstall", "--purge"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains("The Lima VM of earlier versions is still there") && old.is_dir(),
        "{}",
        r.out
    );
    let mut left: Vec<_> = std::fs::read_dir(h.home())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["lima", "mine"]);
}

/// What couldn't work is said before anything is made for it: root, whose files its user couldn't use,
/// and a run directory whose sockets nothing could reach.
#[cfg(target_os = "macos")]
#[test]
fn a_mac_refuses_root_and_too_deep_a_run_directory_at_once() {
    let mut h = Host::new(mac("Apple M1", "15.0"));
    let too_deep = |h: &Host| Ctx {
        run_dir: h.dir.path().join("r".repeat(90)),
        ..h.ctx()
    };
    let run = |ctx: Ctx, args: &[&str]| crate::testkit::run_ctx(|| Ok(ctx), args);
    for (root, says) in [
        (true, "without sudo"),
        (false, "set PROPEL_RUN_DIR to a shorter one"),
    ] {
        h.root = root;
        let r = run(too_deep(&h), &["setup"]);
        assert_eq!((r.code, h.installs()), (8, 0), "{}", r.err);
        assert!(r.err.contains(says), "{}", r.err);
    }
    // One that is set up says so too, whatever it is asked.
    let record = h.home().join("runtime/hvf.lock.json");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(record, "{}").unwrap();
    for (root, says) in [
        (true, "without sudo"),
        (false, "set PROPEL_RUN_DIR to a shorter one"),
    ] {
        h.root = root;
        let r = run(too_deep(&h), &["ls"]);
        assert_eq!(r.code, 8, "{}", r.err);
        assert!(r.err.contains(says), "{}", r.err);
        let r = run(too_deep(&h), &["doctor"]);
        assert!(r.out.contains("Its place") && r.out.contains(says), "{}", r.out);
    }
    // But it can be removed from anywhere.
    let r = run(too_deep(&h), &["uninstall"]);
    assert_eq!(
        (r.code, h.home().join("runtime").exists()),
        (0, false),
        "{}",
        r.err
    );
}

// ---- ctx ----

#[test]
fn fake_probe_files_load_and_bad_ones_are_invalid_arguments() {
    assert!(matches!(golden("apple-vz-nested.json"), HostSnapshot::Linux(_)));
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("mac.json");
    std::fs::write(&p, r#"{"macos":{"chip":"Apple M3","macos_version":"15.0"}}"#).unwrap();
    assert!(matches!(load_fake_probe(&p).unwrap(), HostSnapshot::Macos(_)));
    std::fs::write(&p, "{").unwrap();
    let e = load_fake_probe(&p).unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("PROPEL_FAKE_PROBE="), "{e}");
    let e = load_fake_probe(&d.path().join("missing.json")).unwrap_err();
    assert_eq!(e.exit_code(), 2);
}

#[test]
fn the_run_dir_is_the_systems_or_on_a_mac_the_users() {
    let home = Path::new("/home/u/.propel");
    let want = if cfg!(target_os = "macos") {
        home.join("run")
    } else {
        PathBuf::from("/run/propel")
    };
    assert_eq!(crate::ctx::default_run(home), want);
}

/// A home reached through a link is the same home, so it has one name: what snapshots record stays theirs.
#[cfg(unix)]
#[test]
fn a_home_has_one_name() {
    let d = tempfile::tempdir().unwrap();
    let top = d.path().canonicalize().unwrap();
    let link = top.join("link");
    std::fs::create_dir(top.join("disk")).unwrap();
    std::os::unix::fs::symlink(top.join("disk"), &link).unwrap();
    let at = |home: PathBuf, run: Option<PathBuf>| {
        crate::ctx::dirs(move |k| match k {
            "PROPEL_HOME" => Some(home.clone().into()),
            "PROPEL_RUN_DIR" => run.clone().map(Into::into),
            _ => None,
        })
    };
    let real = at(top.join("disk/propel"), None);
    assert_eq!(real.0, top.join("disk/propel"));
    // Before the home is there, and once it is.
    assert_eq!(at(link.join("propel"), None), real);
    std::fs::create_dir(&real.0).unwrap();
    assert_eq!(at(link.join("propel"), None), real);
    let run = at(link.join("propel"), Some(link.join("run"))).1;
    assert_eq!(run, top.join("disk/run"));
}

#[test]
fn propel_home_defaults() {
    use crate::ctx::default_home;
    let abs = if cfg!(windows) { r"C:\srv\p" } else { "/srv/p" };
    assert_eq!(default_home(Some(abs.into()), None), PathBuf::from(abs));
    let rel = default_home(Some("rel/home".into()), None);
    assert!(rel.is_absolute(), "{rel:?}");
    assert!(rel.ends_with("rel/home"), "{rel:?}");
    let d = default_home(Some("".into()), Some("/home/u".into()));
    if cfg!(target_os = "macos") {
        assert_eq!(d, PathBuf::from("/home/u/.propel"));
        assert_eq!(default_home(None, None), PathBuf::from("~/.propel"));
    } else if cfg!(windows) {
        assert_eq!(d, std::path::absolute("/home/u").unwrap().join("propel"));
        let h = default_home(None, None);
        assert!(h.is_absolute() && h.ends_with("propel"), "{h:?}");
    } else {
        assert_eq!(d, PathBuf::from("/var/lib/propel"));
    }
    use crate::ctx::{clean_token, user_home};
    let env = |vars: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| std::ffi::OsString::from(v))
        }
    };
    let u = user_home(env(&[
        ("HOME", "/home/u"),
        ("USERPROFILE", "/p/u"),
        ("LOCALAPPDATA", ""),
    ]));
    if cfg!(windows) {
        // No LOCALAPPDATA (an SSH session): the profile's, never the working directory.
        assert_eq!(u, Some(PathBuf::from("/p/u").join("AppData").join("Local")));
        assert_eq!(
            user_home(env(&[("LOCALAPPDATA", "/l")])),
            Some(PathBuf::from("/l"))
        );
    } else {
        assert_eq!(u, Some(PathBuf::from("/home/u")));
    }
    assert_eq!(user_home(env(&[])), None);
    assert_eq!(clean_token("\u{FEFF}t0k\r\n").as_deref(), Some("t0k"));
    assert_eq!(clean_token(" \r\n"), None);
}

#[test]
fn ctx_debug_hides_the_boxes() {
    let h = Host::new(golden("aws-kvm-nested.json"));
    let s = format!("{:?}", h.ctx());
    assert!(s.starts_with("Ctx { fake_probe: true, propel_home: "), "{s}");
    assert!(s.ends_with(".. }"), "{s}");
    for depth in [ProbeDepth::Quick, ProbeDepth::Backing, ProbeDepth::Full] {
        assert_eq!(h.ctx().probe(depth), golden("aws-kvm-nested.json"));
    }
}

// ---- the gVisor backend ----

fn no_kvm(name: &str) -> HostSnapshot {
    let mut f = linux(name);
    f.kvm = KvmFacts::missing();
    HostSnapshot::Linux(Box::new(f))
}

/// What `serve` with `args` runs and how, its locks given back.
fn decided(
    h: &Host,
    args: &[&str],
) -> (
    propel_proto::api::BackendId,
    propel_core::backing::BackingDecision,
) {
    let d = crate::serve::decide(&h.ctx(), &serve_args(args)).unwrap();
    (d.backend, d.backing)
}

fn serve_args(argv: &[&str]) -> crate::cli::ServeArgs {
    use clap::Parser;
    let cli =
        crate::cli::Cli::try_parse_from(["propel-engine", "serve"].into_iter().chain(argv.iter().copied()))
            .unwrap();
    let crate::cli::Cmd::Serve(a) = cli.cmd else {
        panic!()
    };
    a
}

#[test]
fn choose_backend_follows_kvm_unless_forced() {
    use crate::cli::BackendArg;
    use propel_proto::api::BackendId;
    let kvm = linux("aws-kvm-nested.json");
    let HostSnapshot::Linux(none) = no_kvm("aws-kvm-nested.json") else {
        unreachable!()
    };
    let choose = crate::host::choose_backend;
    assert_eq!(choose(BackendArg::Auto, &kvm).unwrap(), BackendId::Firecracker);
    assert_eq!(choose(BackendArg::Auto, &none).unwrap(), BackendId::Gvisor);
    assert_eq!(choose(BackendArg::Gvisor, &kvm).unwrap(), BackendId::Gvisor);
    assert_eq!(
        choose(BackendArg::Firecracker, &kvm).unwrap(),
        BackendId::Firecracker
    );
    let e = choose(BackendArg::Firecracker, &none).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("no /dev/kvm"), "{e}");
}

/// A host without KVM: doctor names gVisor as the backend, setup installs it, and both pass.
#[test]
fn setup_and_doctor_pass_on_gvisor_without_kvm() {
    let h = Host::new(no_kvm("aws-kvm-nested.json"));
    let r = h.run(&["doctor"]);
    assert_eq!(r.code, 8, "gVisor isn't installed yet: {}", r.out);
    assert!(r.out.contains("! KVM"), "{}", r.out);
    assert!(
        r.out
            .contains("✓ Backend         no KVM: gVisor (no page sharing, ~1.5 GiB per Paper instance)"),
        "{}",
        r.out
    );
    assert!(r.out.contains("✗ Runtime assets"), "{}", r.out);

    let r = h.run(&["setup", "--ci", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = json(&r.out);
    assert_eq!(v["backend"], "gvisor");
    assert_eq!(v["system"]["udev_rule"], Value::Null, "no /dev/kvm to open up");
    let store = AssetStore::new(&h.home());
    assert!(
        store
            .installed_lock_for(propel_proto::api::BackendId::Gvisor)
            .is_file()
    );
    assert!(!store.installed_lock().exists(), "no Firecracker install");
    let unit = std::fs::read_to_string(h.sysroot().join(propel_core::setup::SERVICE_PATH)).unwrap();
    assert!(
        unit.contains(" serve\n"),
        "auto picks gVisor here by itself: {unit}"
    );
    // Installed: a second setup changes nothing.
    assert_eq!(json(&h.run(&["setup", "--json"]).out)["fresh"], false);
    assert_eq!(h.installs(), 1);

    let r = h.run(&["doctor"]);
    assert_eq!(r.code, 0, "{}\n{}", r.out, r.err);
    assert!(r.out.contains("✓ Runtime assets"), "{}", r.out);
    let v = json(&h.run(&["doctor", "--json"]).out);
    assert_eq!(v["backend"], "gvisor");
    assert_eq!(v["memory_backing"]["mode"], "memfd");

    // serve decides gVisor on its own, its backing memfd.
    let (b, d) = decided(&h, &[]);
    assert_eq!(b, propel_proto::api::BackendId::Gvisor);
    assert_eq!(d.mode, propel_proto::api::MemoryBacking::Memfd);
    assert_eq!(d.reason, propel_core::gvisor::SUMMARY);
    // A Firecracker backing can't be asked of it.
    let e = crate::serve::decide(&h.ctx(), &serve_args(&["--memory-backing", "hugetlb"])).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("gVisor's is always memfd"), "{e}");
    // Nor Firecracker itself.
    let e = crate::serve::decide(&h.ctx(), &serve_args(&["--backend", "firecracker"])).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("no /dev/kvm"), "{e}");
    // Nor a remote tier, refused before the daemon starts.
    let Err(e) = crate::serve::plan(
        &h.ctx(),
        &serve_args(&["--remote-url", "http://127.0.0.1:9/bucket"]),
    ) else {
        panic!("a remote tier on gVisor was planned");
    };
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("remote tiers (--remote-url)"), "{e}");
}

/// Whoever updates only the program is told by the daemon, which starts all the same and changes nothing.
#[test]
fn serve_says_that_the_runtime_assets_are_another_builds() {
    let mut h = Host::new(golden("aws-kvm-nested.json"));
    let r = h.run(&["setup"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let args = serve_args(&["--memory-backing", "file-4k"]);
    let note = |h: &Host| crate::serve::plan(&h.ctx(), &args).unwrap().assets_note;
    assert_eq!(note(&h), None);
    h.payload = || {
        let mut newer = payload()?;
        newer.guest_init.push(b'2');
        Ok(newer)
    };
    let said = note(&h).unwrap();
    assert!(
        said.ends_with("`sudo propel-engine setup` installs the right ones"),
        "{said}"
    );
    assert_eq!(h.installs(), 1, "it installs nothing by itself");
    // A dev build has none to compare them with.
    h.payload = stub_payload;
    assert_eq!(note(&h), None);
}

/// Without KVM and without gVisor installed, `serve` names both and how to get gVisor.
#[test]
fn serve_without_kvm_or_gvisor_is_env_unsupported() {
    let h = Host::new(no_kvm("aws-kvm-nested.json"));
    let e = crate::serve::decide(&h.ctx(), &serve_args(&[])).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("no /dev/kvm"), "{e}");
    assert!(
        e.to_string()
            .contains("gVisor (the backend without KVM) is not installed"),
        "{e}"
    );
    assert!(e.to_string().contains("sudo propel-engine setup"), "{e}");
}

/// `--backend gvisor` on a KVM host: setup installs gVisor and writes the choice into the unit;
/// serve takes it.
#[test]
fn a_forced_gvisor_setup_sticks_on_a_kvm_host() {
    let h = Host::new(golden("aws-kvm-nested.json"));
    let r = h.run(&["setup", "--backend", "gvisor"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .contains("✓ Backend         gVisor sandboxes (no page sharing, ~1.5 GiB per Paper instance)\n"),
        "{}",
        r.out
    );
    assert!(r.out.contains("gVisor release-20261207.3"), "{}", r.out);
    let unit = std::fs::read_to_string(h.sysroot().join(propel_core::setup::SERVICE_PATH)).unwrap();
    assert!(unit.contains(" serve --backend gvisor\n"), "{unit}");
    let (b, d) = decided(&h, &["--backend", "gvisor"]);
    assert_eq!(b, propel_proto::api::BackendId::Gvisor);
    assert_eq!(d.reason, propel_core::gvisor::FORCED);
    // Auto still picks Firecracker here: its assets are what it needs.
    let (b, _) = decided(&h, &[]);
    assert_eq!(b, propel_proto::api::BackendId::Firecracker);
    // Doctor checks what it is asked: auto (Firecracker) lacks its assets, gVisor passes.
    let r = h.run(&["doctor", "--json"]);
    assert_eq!(r.code, 8, "{}", r.out);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&r.out).unwrap()["backend"],
        "firecracker"
    );
    let r = h.run(&["doctor", "--backend", "gvisor", "--json"]);
    assert_eq!(r.code, 0, "{}", r.out);
    let v = serde_json::from_str::<serde_json::Value>(&r.out).unwrap();
    assert_eq!(v["backend"], "gvisor");
    let check = |id: &str| {
        v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(check("kvm")["status"], "pass");
    assert_eq!(check("backend")["summary"], propel_core::gvisor::FORCED);
    assert_eq!(check("assets")["status"], "pass");
    assert_eq!(v["memory_backing"]["reason"], propel_core::gvisor::FORCED);
    // `--backend firecracker` is checked as Firecracker.
    let r = h.run(&["doctor", "--backend", "firecracker", "--json"]);
    assert_eq!(
        (
            r.code,
            serde_json::from_str::<serde_json::Value>(&r.out).unwrap()["backend"].as_str()
        ),
        (8, Some("firecracker"))
    );
}
