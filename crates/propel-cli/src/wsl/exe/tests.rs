//! The real runner against a stub `wsl.exe` (a shell script).

use super::*;
use propel_proto::ErrorCode;
use std::path::Path;
#[cfg(unix)]
use std::time::Instant;

#[test]
fn long_arguments_are_shortened_in_messages() {
    let long = "x".repeat(100);
    assert_eq!(
        show_args(&["-d", "propel", &long]),
        format!("-d propel {}…", "x".repeat(40))
    );
    assert_eq!(show_args(&["--list", "--verbose"]), "--list --verbose");
}

#[test]
fn a_failure_shows_the_outputs_last_lines() {
    assert_eq!(tail_of("a\n\nb\nc\nd\ne\n"), "b / c / d / e");
    assert_eq!(tail_of("  \n"), "no output");
}

#[cfg(unix)]
#[test]
fn a_childs_exit_is_its_code_or_128_plus_its_signal() {
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(exit_code(std::process::ExitStatus::from_raw(3 << 8)), 3);
    assert_eq!(exit_code(std::process::ExitStatus::from_raw(0)), 0);
    // SIGKILL, SIGINT.
    assert_eq!(exit_code(std::process::ExitStatus::from_raw(9)), 137);
    assert_eq!(exit_code(std::process::ExitStatus::from_raw(2)), 130);
}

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
}

/// The real runner's `run`, `run_within`, `attach` and `spawn` all start `wsl.exe` in `/`
/// here, never the caller's directory.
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
