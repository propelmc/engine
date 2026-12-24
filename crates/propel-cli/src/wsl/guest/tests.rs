//! The scripts of the distro, run by a real shell in a directory of the test's instead of `/`.

use super::*;
#[cfg(unix)]
use std::path::{Path, PathBuf};

#[test]
fn idle_timeouts_parse_and_print() {
    assert_eq!("off".parse::<IdleTimeout>(), Ok(IdleTimeout::Off));
    assert_eq!("OFF".parse::<IdleTimeout>(), Ok(IdleTimeout::Off));
    assert_eq!("0".parse::<IdleTimeout>(), Ok(IdleTimeout::Off));
    assert_eq!("0s".parse::<IdleTimeout>(), Ok(IdleTimeout::Off));
    assert_eq!(
        "2h".parse::<IdleTimeout>(),
        Ok(IdleTimeout::After(HumanDuration::from_secs(7200)))
    );
    assert!("30s".parse::<IdleTimeout>().unwrap_err().contains("at least 1m"));
    assert!("soon".parse::<IdleTimeout>().unwrap_err().contains("(or `off`)"));
    assert_eq!(IdleTimeout::default().to_string(), "15m");
    assert_eq!(IdleTimeout::Off.to_string(), "off");
}

#[test]
fn the_idle_dropin_overrides_execstart() {
    let d = idle_dropin(IdleTimeout::default());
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
}

/// What is a file (`wsl/install.sh`) agrees with what is built here.
#[test]
fn the_install_script_checks_systemd_and_writes_the_default_dropin() {
    let s = INSTALL_SCRIPT.strip_suffix('\n').unwrap();
    assert!(!s.contains('\n'), "one line: it is an argument of wsl.exe");
    assert!(s.starts_with("set -e; [ -d /run/systemd/system ] || {"));
    assert!(s.contains(&format!(" install -m 0755 {STAGING} {BIN}; rm -f {STAGING};")));
    assert!(s.contains(&format!(
        "fresh=; [ -e {IDLE_DROPIN} ] || {{ {}; fresh=1; }};",
        write_idle(IdleTimeout::default())
    )));
    assert!(s.ends_with("systemctl restart propel.service"));
}

/// `text` with the distro's paths moved under `dir`.
#[cfg(unix)]
fn moved(dir: &Path, text: &str) -> String {
    let root = dir.to_str().unwrap();
    text.replace("/run/systemd/system", &format!("{root}/systemd"))
        .replace("/etc/systemd/system", &format!("{root}/etc"))
        .replace("/usr/local/bin", &format!("{root}/bin"))
        .replace(STAGING, &format!("{root}/propel.new"))
}

/// Runs `script` with `sh`, inside `dir` instead of `/` ([`moved`]), and `systemctl` recorded (one
/// line each) in `dir/log`; what it recorded. Like systemd, `systemctl enable|disable` fails while there
/// is no `propel.service` unit ([`unit_in`]), and `reset-failed` for one that isn't loaded.
#[cfg(unix)]
fn sh_in(dir: &Path, script: &str) -> Result<Vec<String>, String> {
    let log = dir.join("log");
    let _ = std::fs::remove_file(&log);
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "systemctl() {{ echo \"systemctl $*\" >> {log}; \
             case $1 in enable|disable) [ -e {unit} ] || {{ echo \"no unit: $*\" >&2; return 1; }};; \
             reset-failed) return 1;; esac; }}; {script}",
            log = log.display(),
            unit = unit_in(dir).display(),
            script = moved(dir, script)
        ))
        .output()
        .unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let log = std::fs::read_to_string(&log).unwrap_or_default();
    Ok(log.lines().map(str::to_owned).collect())
}

/// A distro whose systemd runs, at `dir`.
#[cfg(unix)]
fn distro() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    for p in ["systemd", "bin", "etc/propel.service.d"] {
        std::fs::create_dir_all(d.path().join(p)).unwrap();
    }
    d
}

/// The binary the install script takes, whose `setup` writes the unit, or fails.
#[cfg(unix)]
fn stage(dir: &Path, works: bool) {
    let body = if works {
        format!(
            "#!/bin/sh\necho \"propel-engine $*\" >> {}\n: > {}\n",
            dir.join("log").display(),
            unit_in(dir).display()
        )
    } else {
        "#!/bin/sh\nexit 1\n".to_owned()
    };
    std::fs::write(dir.join("propel.new"), body).unwrap();
}

#[cfg(unix)]
fn dropin_in(dir: &Path) -> PathBuf {
    dir.join("etc/propel.service.d/wsl-idle.conf")
}

/// Where the `propel.service` unit is that `propel-engine setup` writes.
#[cfg(unix)]
fn unit_in(dir: &Path) -> PathBuf {
    dir.join("etc/propel.service")
}

#[cfg(unix)]
#[test]
fn the_idle_script_writes_the_dropin_and_restarts_the_daemon() {
    let d = distro();
    let t = IdleTimeout::default();
    std::fs::write(unit_in(d.path()), "").unwrap();
    let log = sh_in(d.path(), &idle_script(t)).unwrap();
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
    let log = sh_in(d.path(), &idle_script(IdleTimeout::Off)).unwrap();
    assert_eq!(
        std::fs::read_to_string(dropin_in(d.path())).unwrap(),
        idle_dropin(IdleTimeout::Off)
    );
    assert_eq!(log[1], "systemctl disable --quiet propel.service");
    assert!(!d.path().join("etc/propel.service.d/wsl-idle.conf.new").exists());
}

#[cfg(unix)]
#[test]
fn the_install_script_refuses_a_distro_without_systemd() {
    let d = distro();
    stage(d.path(), true);
    std::fs::remove_dir(d.path().join("systemd")).unwrap();
    let e = sh_in(d.path(), INSTALL_SCRIPT).unwrap_err();
    assert!(e.contains("systemd is not running in the propel distro"), "{e}");
    assert!(!d.path().join("bin/propel-engine").exists(), "nothing installed");
}

#[cfg(unix)]
#[test]
fn the_install_script_writes_the_default_dropin_once_and_keeps_a_setting() {
    let d = distro();
    let dir = d.path();
    // A fresh distro: no unit until the new binary's `setup` writes it.
    std::fs::remove_dir(dir.join("etc/propel.service.d")).unwrap();
    stage(dir, true);
    let log = sh_in(dir, INSTALL_SCRIPT).unwrap();
    assert_eq!(
        std::fs::read_to_string(dropin_in(dir)).unwrap(),
        moved(dir, &idle_dropin(IdleTimeout::default()))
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
    assert!(dir.join("bin/propel-engine").exists() && !dir.join("propel.new").exists());
    // An upgrade keeps what `vm config --idle-timeout` set (off here).
    std::fs::write(dropin_in(dir), idle_dropin(IdleTimeout::Off)).unwrap();
    stage(dir, true);
    let log = sh_in(dir, INSTALL_SCRIPT).unwrap();
    assert_eq!(
        std::fs::read_to_string(dropin_in(dir)).unwrap(),
        idle_dropin(IdleTimeout::Off)
    );
    assert!(!log.iter().any(|l| l.contains(" enable ")), "{log:?}");
    assert_eq!(log.last().unwrap(), "systemctl restart propel.service");
}

/// A distro installed before the rename: its `propel` and `ppl` go, and its drop-in (a custom
/// `--idle-exit` here) runs `propel-engine serve` from now on, the setting and comments kept.
#[cfg(unix)]
#[test]
fn the_install_script_upgrades_a_pre_rename_distro_keeping_its_idle_setting() {
    let d = distro();
    let dir = d.path();
    std::fs::write(unit_in(dir), "").unwrap();
    for old in ["bin/propel", "bin/ppl"] {
        std::fs::write(dir.join(old), "old").unwrap();
    }
    let old = "# Installed by propel on Windows; change it with: propel vm config --idle-timeout DUR|off\n\
               # After 2h with no instance\n[Service]\nExecStart=\n\
               ExecStart=/usr/local/bin/propel serve --idle-exit 2h\n";
    std::fs::write(dropin_in(dir), moved(dir, old)).unwrap();
    // A failed `setup` stops the script before the old binary goes: the unit it hasn't
    // rewritten still names one that exists.
    stage(dir, false);
    sh_in(dir, INSTALL_SCRIPT).unwrap_err();
    assert!(dir.join("bin/propel").exists() && dir.join("bin/ppl").exists());
    stage(dir, true);
    let log = sh_in(dir, INSTALL_SCRIPT).unwrap();
    let new = old.replace(
        "/usr/local/bin/propel serve",
        "/usr/local/bin/propel-engine serve",
    );
    assert_eq!(std::fs::read_to_string(dropin_in(dir)).unwrap(), moved(dir, &new));
    assert!(!dir.join("etc/propel.service.d/wsl-idle.conf.new").exists());
    assert!(!dir.join("bin/propel").exists() && !dir.join("bin/ppl").exists());
    assert!(dir.join("bin/propel-engine").exists());
    assert!(
        !log.iter().any(|l| l.contains(" enable ")),
        "the setting is kept: {log:?}"
    );
}

/// A distro whose drop-in has the default of before gets today's; 30 minutes that somebody sets from
/// now on are theirs.
#[cfg(unix)]
#[test]
fn the_install_script_moves_the_earlier_default_to_todays() {
    let d = distro();
    let dir = d.path();
    std::fs::write(unit_in(dir), "").unwrap();
    let half_hour = idle_dropin(IdleTimeout::After(HumanDuration::from_secs(30 * 60)));
    let earlier = half_hour.replace("# Written by propel on ", "# Installed by propel on ");
    assert_ne!(earlier, half_hour);
    let longer = earlier.replace("30m", "30m30s");
    for (there, want) in [
        (&earlier, &idle_dropin(IdleTimeout::default())),
        (&half_hour, &half_hour),
        (&longer, &longer),
    ] {
        std::fs::write(dropin_in(dir), moved(dir, there)).unwrap();
        stage(dir, true);
        sh_in(dir, INSTALL_SCRIPT).unwrap();
        assert_eq!(std::fs::read_to_string(dropin_in(dir)).unwrap(), moved(dir, want));
    }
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
            .arg(stage_script(sha).replace(STAGING, staged.to_str().unwrap()))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        c.wait().unwrap().success()
    };
    let sha = propel_core::digest::Sha256Hex::of(b"binary").to_string();
    assert!(stage(&sha, b"binary"));
    assert_eq!(std::fs::read(&staged).unwrap(), b"binary");
    assert!(!stage(&sha, b"bina"), "a truncated pipe is refused");
}

#[test]
fn a_diagnosis_names_failed_units_and_their_log() {
    let text = "Id=propel.service\nActiveState=failed\nResult=start-limit-hit\n\nId=propel.socket\nActiveState=inactive\nResult=success\n--- journal\nline one\n\n  \nline two\n";
    let (units, journal) = parse_diagnosis(text);
    assert_eq!(units.len(), 2);
    assert_eq!(
        units[0],
        UnitState {
            id: "propel.service".into(),
            active: "failed".into(),
            result: "start-limit-hit".into(),
        }
    );
    assert_eq!(journal, ["line one", "line two"]);
    assert_eq!(
        failure_message(&units, &journal).unwrap(),
        "propel.service failed (start-limit-hit) in propel; its last log lines:\n    line one\n    line two"
    );
    assert_eq!(
        failure_message(&units, &[]).unwrap(),
        "propel.service failed (start-limit-hit) in propel; it logged nothing"
    );
    // A listening socket restarts the service on the next connection: not failed yet.
    let mut listening = units.clone();
    listening[1].active = "active".into();
    assert_eq!(failure_message(&listening, &journal), None);
    assert_eq!(failure_message(&units[1..], &journal), None, "nothing failed");
    assert_eq!(parse_diagnosis(""), (vec![], vec![]));
    assert_eq!(parse_diagnosis("garbage=1\n").0, vec![]);
}

/// The token the bridge mirrors is the one the daemon writes in its state directory.
#[test]
fn the_guest_token_is_in_the_daemons_state_directory() {
    assert_eq!(
        TOKEN,
        format!(
            "/{}/{}",
            propel_core::setup::STATE_DIR,
            propel_core::daemon::listen::TOKEN_FILE
        )
    );
}
