//! The bridge's shared pieces, on every platform (the Lima and WSL tests drive the flows).

use super::*;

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
fn dropins_are_written_atomically_in_single_quotes() {
    let t = IdleTimeout::After(HumanDuration::from_secs(600));
    let d = idle_dropin_with("# head\n", "# off\n", "# after {d}\n", " --x", t);
    assert_eq!(
        d,
        "# head\n# after 10m\n[Service]\nExecStart=\nExecStart=/usr/local/bin/propel-engine serve --idle-exit 10m --x\n"
    );
    assert_eq!(
        idle_dropin_with("# head\n", "# off\n", "", "", IdleTimeout::Off),
        "# head\n# off\n"
    );
    assert_eq!(
        write_dropin("/etc/a/b.conf", "x\ny\n"),
        "mkdir -p /etc/a; printf '%s\\n' 'x' 'y' > /etc/a/b.conf.new; mv /etc/a/b.conf.new /etc/a/b.conf"
    );
    assert_eq!(
        write_dropin("b.conf", "x"),
        "mkdir -p /; printf '%s\\n' 'x' > b.conf.new; mv b.conf.new b.conf"
    );
    assert_eq!(boot_idle(t), "systemctl enable --quiet propel.service");
    assert_eq!(
        boot_idle(IdleTimeout::Off),
        "systemctl disable --quiet propel.service"
    );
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
        failure_message_in("vm", &units, &journal).unwrap(),
        "propel.service failed (start-limit-hit) in vm; its last log lines:\n    line one\n    line two"
    );
    assert_eq!(
        failure_message_in("vm", &units, &[]).unwrap(),
        "propel.service failed (start-limit-hit) in vm; it logged nothing"
    );
    // A listening socket restarts the service on the next connection: not failed yet.
    let mut listening = units.clone();
    listening[1].active = "active".into();
    assert_eq!(failure_message_in("vm", &listening, &journal), None);
    assert_eq!(
        failure_message_in("vm", &units[1..], &journal),
        None,
        "nothing failed"
    );
    assert_eq!(parse_diagnosis(""), (vec![], vec![]));
    assert_eq!(parse_diagnosis("garbage=1\n").0, vec![]);
}

#[test]
fn tails_and_progress_lines() {
    assert_eq!(tail_of("a\n\nb\nc\nd\ne\n"), "b / c / d / e");
    assert_eq!(tail_of("  \n"), "no output");
    assert_eq!(stderr_tail(b"x\ny"), "x / y");
    assert_eq!(
        upgrading_in("vm", Some("a"), "b"),
        "Upgrading the propel daemon in vm (build a → b)…"
    );
    assert_eq!(
        upgrading_in("vm", None, "b"),
        "Reinstalling the propel daemon in vm (build b)…"
    );
}

#[test]
fn embedded_payloads_match_their_digests() {
    for p in [Payload::embedded(), Payload::embedded_x86_64()] {
        assert_eq!(p.present(), p.sha256.is_some());
        if let Some(s) = p.sha256 {
            assert_eq!(s, propel_core::digest::Sha256Hex::of(p.bytes).to_string());
            assert!(p.bytes.starts_with(b"\x7fELF"));
        }
    }
    let stub = Payload {
        bytes: b"",
        sha256: None,
    };
    assert!(!stub.present());
}

#[test]
fn statuses_serialize_only_what_the_platform_has() {
    let m = Machine {
        status: "running".into(),
        running: true,
        asleep: false,
        cpus: Some(8),
        memory: Some(11 << 30),
        disk: None,
    };
    let s = base_status("vm", Some(&m));
    assert_eq!((s.cpus, s.memory_gib, s.disk_gib), (Some(8), Some(11), None));
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"name": "vm", "status": "running", "cpus": 8, "memory_gib": 11})
    );
    assert_eq!(base_status("vm", None).status, "absent");
    let d = DaemonInfo {
        version: "0.1.0".into(),
        build_id: "b1".into(),
        current: true,
        instances: 0,
        prepares_in_flight: 0,
        backend: None,
    };
    assert_eq!(serde_json::to_value(&d).unwrap().get("backend"), None);
    assert!(elapsed_ms(Instant::now()) < 1000);
}

#[cfg(unix)]
#[test]
fn output_within_captures_or_kills() {
    let sh = |script: &str| {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg(script);
        c
    };
    let o = output_within(
        sh("echo out; echo err >&2"),
        Duration::from_secs(5),
        "`sh`",
        |_| unreachable!(),
    )
    .unwrap();
    assert_eq!(
        (o.stdout.as_slice(), o.stderr.as_slice()),
        (&b"out\n"[..], &b"err\n"[..])
    );
    let t = Instant::now();
    let e = output_within(
        sh("sleep 5"),
        Duration::from_millis(100),
        "`sh`",
        |_| unreachable!(),
    )
    .unwrap_err();
    assert!(e.to_string().contains("`sh` gave no answer within 0.1 s"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(4));
    let e = output_within(
        std::process::Command::new("propel-test-no-such-program"),
        Duration::from_secs(1),
        "`x`",
        |e| PropelError::Internal(format!("spawn: {}", e.kind())),
    )
    .unwrap_err();
    assert!(e.to_string().contains("spawn: entity not found"), "{e}");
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

/// The token the bridges mirror is the one the daemon writes in its state directory.
#[test]
fn the_guest_token_is_in_the_daemons_state_directory() {
    assert_eq!(
        GUEST_TOKEN,
        format!(
            "/{}/{}",
            propel_core::setup::STATE_DIR,
            propel_core::daemon::listen::TOKEN_FILE
        )
    );
}
