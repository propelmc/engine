//! The debug commands against the real guest servers (`propel-guest-init`'s testkit fake VM).

use propel_guest_init::testkit::{FakeVm, fake_vm};
use propel_proto::api::BackendId;
use propel_proto::{ErrorBody, ErrorCode};
use serde_json::Value;
use std::time::Duration;

const REAL_LP_LINE: &str =
    include_str!("../../../propel-core/tests/golden/mc/luckperms-5.5.71-creategroup-term-linux.log");

struct Run {
    code: u8,
    out: String,
    err: String,
}

/// Runs the real context as a non-root user, so the root checks behave the same under `sudo`.
fn propel(args: &[&str]) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let ctx = || {
        Ok(crate::ctx::Ctx {
            is_root: false,
            ..crate::ctx::Ctx::from_env()?
        })
    };
    let code = crate::run_with(
        std::iter::once("propel-engine").chain(args.iter().copied()),
        ctx,
        &mut out,
        &mut err,
    );
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn vm(debug_exec: bool) -> (FakeVm, String) {
    let vm = fake_vm(0, 0, debug_exec, REAL_LP_LINE);
    let dir = vm.dir.path().display().to_string();
    (vm, dir)
}

fn code_of(r: &Run) -> ErrorCode {
    let b: ErrorBody = serde_json::from_str(r.err.trim()).unwrap_or_else(|e| panic!("{e}: {}", r.err));
    b.error.code
}

#[test]
fn step_moves_the_guest_wall_clock_by_the_offset() {
    // The fake guest starts an hour behind and lands its first step 200 ms late: two steps.
    let vm = fake_vm(200_000_000, 0, false, REAL_LP_LINE);
    let dir = vm.dir.path().display().to_string();
    let r = propel(&["debug", "step", "--instance", &dir, "--offset", "+24h", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["rc"], 0);
    assert_eq!(v["steps"], 2);
    assert_eq!(v["offset_ms"], 86_400_000);
    assert_eq!(v["rng_injected"], 32);
    let moved_h = v["guest_wall_moved_ms"].as_f64().unwrap() / 3.6e6;
    assert!((moved_h - 25.0).abs() < 0.01, "moved {moved_h} h");
    assert!(v["guest_wall_delta_ms"].as_f64().unwrap().abs() < 1000.0);

    let r = propel(&[
        "debug",
        "step",
        "--instance",
        &dir,
        "--offset",
        "-1h",
        "--no-inject",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    // From host+24h back to host-1h.
    let moved: f64 = r
        .out
        .split("moved ")
        .nth(1)
        .unwrap()
        .split(" s,")
        .next()
        .unwrap()
        .parse()
        .unwrap();
    // One step, or a second where a busy machine had this one's answer come late (`propel-core` counts them).
    let steps = ["READY rc=0 steps=1 offset=-1h ", "READY rc=0 steps=2 offset=-1h "];
    assert!(steps.iter().any(|s| r.out.starts_with(s)), "{}", r.out);
    assert!((moved + 90_000.0).abs() < 1.0, "{}", r.out);
    assert!(r.out.contains(" 0 entropy bytes injected"), "{}", r.out);
}

#[test]
fn exec_expect_matches_the_real_luckperms_line_after_stripping_ansi() {
    let (_vm, dir) = vm(false);
    let r = propel(&[
        "debug",
        "exec",
        "--instance",
        &dir,
        "--expect",
        "ansicap was successfully created",
        "lp creategroup ansicap",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .trim_end()
            .ends_with("[LP] ansicap was successfully created."),
        "{:?}",
        r.out
    );
    assert!(!r.out.contains('\x1b'));

    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir,
        "--idle",
        "100ms",
        "hello",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["matched"], false);
    assert_eq!(v["lines"][0], "[12:00:01 INFO]: > hello");

    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir,
        "--expect",
        "never",
        "--timeout",
        "300ms",
        "quiet",
    ]);
    assert_eq!(code_of(&r), ErrorCode::ExpectNotMatched);
    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir,
        "--expect",
        "(",
        "x",
    ]);
    assert_eq!(code_of(&r), ErrorCode::InvalidArgument);
}

#[test]
fn shell_exec_needs_debug_exec_and_reports_its_status() {
    let (_vm, dir) = vm(true);
    let r = propel(&[
        "debug",
        "exec",
        "--instance",
        &dir,
        "--shell",
        "--",
        "sh",
        "-c",
        "echo hi; echo oops >&2",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!((r.out.as_str(), r.err.as_str()), ("hi\n", "oops\n"));
    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir,
        "--shell",
        "--",
        "sh",
        "-c",
        "exit 3",
    ]);
    // The guest command's status is propel's, with nothing on stderr.
    assert_eq!((r.code, r.err.as_str()), (3, ""));
    let first: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(first["status"], 3);

    let (_vm2, dir2) = vm(false);
    let r = propel(&[
        "--json",
        "debug",
        "exec",
        "--instance",
        &dir2,
        "--shell",
        "--",
        "true",
    ]);
    assert_ne!(r.code, 0);
    assert!(r.err.contains("debug_exec"), "{}", r.err);
}

#[test]
fn logs_print_from_an_offset_and_follow_until_the_log_ends() {
    let (_vm, dir) = vm(false);
    let r = propel(&["debug", "logs", "--instance", &dir]);
    assert_eq!(r.code, 0, "{}", r.err);
    let first = r.out.lines().next().unwrap().to_owned();
    assert!(first.contains("Done (1.0s)!"), "{}", r.out);
    let r = propel(&[
        "debug",
        "logs",
        "--instance",
        &dir,
        "--from",
        &(first.len() + 1).to_string(),
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(!r.out.contains("Done ("), "{}", r.out);

    // `stop` ends the server, which closes the log: follow drains it and returns.
    assert_eq!(
        propel(&["debug", "exec", "--instance", &dir, "--idle", "100ms", "hello"]).code,
        0
    );
    assert_eq!(
        propel(&["debug", "exec", "--instance", &dir, "--idle", "300ms", "stop"]).code,
        0
    );
    let r = propel(&["debug", "logs", "--instance", &dir, "-f"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("> hello"), "{}", r.out);
}

#[test]
fn control_sends_one_raw_request() {
    let (_vm, dir) = vm(false);
    let r = propel(&["debug", "control", "--instance", &dir, r#"{"op":"health"}"#]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["java"]["state"], "running");
    for bad in [r#"{"op":"nope"}"#, "not json", r#"{"op":"logs.follow","from":0}"#] {
        let r = propel(&["--json", "debug", "control", "--instance", &dir, bad]);
        assert_eq!(code_of(&r), ErrorCode::InvalidArgument, "{bad}");
    }
    let r = propel(&[
        "--json",
        "debug",
        "control",
        "--instance",
        &dir,
        r#"{"op":"flush"}"#,
    ]);
    assert_ne!(r.code, 0);
    assert!(r.err.contains("unsupported"), "{}", r.err);
}

#[test]
fn a_missing_instance_is_not_found() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().display().to_string();
    for args in [
        vec!["--json", "debug", "step", "--instance", &dir],
        vec!["--json", "debug", "logs", "--instance", &dir],
        vec![
            "--json",
            "debug",
            "control",
            "--instance",
            &dir,
            r#"{"op":"health"}"#,
        ],
        vec!["--json", "debug", "exec", "--instance", &dir, "list"],
    ] {
        assert_eq!(code_of(&propel(&args)), ErrorCode::NotFound, "{args:?}");
    }
    if std::env::var_os("PROPEL_RUN_DIR").is_none() {
        assert_eq!(
            crate::ctx::Ctx::from_env().unwrap().instances_dir(),
            if cfg!(target_os = "macos") {
                crate::ctx::Ctx::from_env()
                    .unwrap()
                    .propel_home
                    .join("run/instances")
            } else {
                "/run/propel/instances".into()
            }
        );
    }
    assert_eq!(
        super::dur(propel_core::duration::HumanDuration::from_millis(0)),
        Duration::from_millis(1)
    );
}

#[test]
fn boot_refuses_without_linux_root_and_assets() {
    let d = tempfile::tempdir().unwrap();
    let r = propel(&["--json", "debug", "boot", &d.path().display().to_string()]);
    assert_eq!(code_of(&r), ErrorCode::EnvUnsupported, "{}", r.err);
    // The command is hidden from help but parses.
    assert!(!propel(&["--help"]).out.contains("\n  debug "));
    assert_eq!(propel(&["debug", "boot", "--help"]).code, 0);
}

/// Argument mistakes fail as such everywhere, before the platform and root checks.
#[test]
fn boot_arguments_are_checked_before_anything_else() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().display().to_string();
    let img = d.path().join("server.ext4");
    std::fs::write(&img, "").unwrap();
    let img = img.display().to_string();
    let missing = d.path().join("nope").display().to_string();
    for (args, code, needle) in [
        (
            vec![dir.as_str(), "--port", "25565"],
            ErrorCode::InvalidArgument,
            "--port: 25565",
        ),
        (
            vec![dir.as_str(), "--java-arg=-Xmx1G"],
            ErrorCode::InvalidArgument,
            "--java-arg",
        ),
        (
            vec![dir.as_str(), "--dns", "1.1.1.1"],
            ErrorCode::InvalidArgument,
            "--dns needs --egress nat",
        ),
        (
            vec![dir.as_str(), "--heap-mib", "2048"],
            ErrorCode::InvalidArgument,
            "smaller than --memory-mib 2048",
        ),
        (
            vec![dir.as_str(), "--bake"],
            ErrorCode::InvalidArgument,
            "--bake of a directory needs --image",
        ),
        (
            vec![img.as_str(), "--egress", "nat"],
            ErrorCode::InvalidArgument,
            "an image carries",
        ),
        (
            vec![img.as_str(), "--heap-mib", "512"],
            ErrorCode::InvalidArgument,
            "an image carries",
        ),
        (vec![missing.as_str()], ErrorCode::NotFound, "nope"),
    ] {
        let mut argv = vec!["--json", "debug", "boot"];
        argv.extend(args.iter().copied());
        let r = propel(&argv);
        assert_eq!(code_of(&r), code, "{args:?}: {}", r.err);
        assert!(r.err.contains(needle), "{args:?}: {}", r.err);
    }
    // Valid arguments reach the platform/root check.
    for args in [
        vec![
            dir.as_str(),
            "--egress",
            "nat",
            "--dns",
            "9.9.9.9",
            "--port",
            "8123",
        ],
        vec![img.as_str(), "--port", "8123"],
    ] {
        let mut argv = vec!["--json", "debug", "boot"];
        argv.extend(args.iter().copied());
        let r = propel(&argv);
        assert_eq!(code_of(&r), ErrorCode::EnvUnsupported, "{args:?}: {}", r.err);
    }
    // The slot range is the slot table's.
    assert_ne!(propel(&["debug", "boot", &dir, "--slot", "256"]).code, 0);
}

/// The launch config a server directory's image gets.
#[test]
fn a_directory_boot_plans_its_launch_config() {
    use clap::Parser;
    let d = tempfile::tempdir().unwrap();
    let parse = |extra: &[&str]| {
        let mut argv = vec!["propel", "debug", "boot", d.path().to_str().unwrap()];
        argv.extend(extra);
        match crate::cli::Cli::try_parse_from(argv).unwrap().cmd {
            crate::cli::Cmd::Debug(crate::cli::DebugCmd::Boot(a)) => super::boot_plan(&a).unwrap(),
            _ => unreachable!(),
        }
    };
    let super::Server::Dir { launch, out } = parse(&["--egress", "nat", "--java-arg=-Dx=1"]) else {
        panic!()
    };
    assert_eq!(out, None);
    assert!(launch.debug_exec);
    assert_eq!(launch.network.egress, propel_proto::guest::LaunchEgress::Nat);
    assert_eq!(launch.network.dns, propel_proto::guest::DEFAULT_NAT_DNS);
    assert_eq!(
        launch.java.args,
        propel_core::resolved::jvm_args(
            Default::default(),
            BackendId::Firecracker,
            propel_core::recipe::DEFAULT_MEMORY_MIB,
            propel_core::recipe::DEFAULT_VCPUS,
            1024,
            &["-Dx=1".into()]
        )
    );
    let super::Server::Dir { launch, .. } = parse(&["--memory-mib", "4096", "--vcpus", "8"]) else {
        panic!()
    };
    assert_eq!(launch.network, propel_proto::guest::LaunchNetwork::default());
    assert_eq!(
        launch.java.args,
        propel_core::resolved::jvm_args(Default::default(), BackendId::Firecracker, 4096, 8, 2048, &[])
    );
}
