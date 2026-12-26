use super::*;
#[cfg(unix)]
use propel_proto::guest::{LaunchEgress, LaunchNetwork};

fn launch() -> LaunchConfig {
    LaunchConfig::new(crate::resolved::jvm_args(
        Default::default(),
        propel_proto::api::BackendId::Firecracker,
        2048,
        2,
        1024,
        &["-Dx=1".into()],
    ))
}

#[test]
fn ad_hoc_ports_and_java_args_follow_the_recipe_rules() {
    check_extra_ports(&[8123, 8124]).unwrap();
    let e = check_extra_ports(&[25565, 8123, 8123]).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("--port: 25565 is not allowed"), "{e}");
    assert!(e.to_string().contains("; duplicate 8123"), "{e}");
    check_java_args(&["-Dok=1".into()]).unwrap();
    let e = check_java_args(&["-Dok=1".into(), "-Xmx4G".into()]).unwrap_err();
    assert!(
        e.to_string().contains(r#"--java-arg "-Xmx4G": set the heap"#),
        "{e}"
    );
}

#[test]
fn image_sizes_and_mke2fs_call() {
    assert_eq!(image_mib(0, GuestMode::Run), 64);
    assert_eq!(image_mib((1 << 20) + 1, GuestMode::Run), 66);
    assert_eq!(image_mib(100 << 20, GuestMode::Bake), 2148);
    assert_eq!(
        crate::tool::mke2fs_args(&mke2fs_options(), Path::new("/s"), Path::new("/i.ext4"), 66).join(" "),
        "-q -F -t ext4 -L propel-server -m 0 -E root_owner=0:0,hash_seed=5e1f0c3a-7b52-4d86-9a4e-c2d1b7f3806d \
         -d /s /i.ext4 66M"
    );
}

#[test]
fn done_lines_parse_with_or_without_colour() {
    let plain = r#"[12:00:00 INFO]: Done (12.345s)! For help, type "help""#;
    assert_eq!(done_secs(plain), Some(12.345));
    let coloured = "\x1b[m[12:00:00 INFO]: \x1b[92mDone (3.5s)! For help, type \"help\"\x1b[m";
    assert_eq!(done_secs(coloured), Some(3.5));
    for bad in [
        "Done loading",
        "Done (x)! ",
        "Done (3.5s) For",
        "[INFO]: Done (3.5)! x",
        "nothing",
    ] {
        assert_eq!(done_secs(bad), None, "{bad}");
    }
}

#[test]
fn a_server_dir_needs_its_jar_and_the_eula() {
    let d = tempfile::tempdir().unwrap();
    let l = launch();
    assert!(
        check_server_dir(d.path(), &l)
            .unwrap_err()
            .to_string()
            .contains("paper.jar is missing")
    );
    std::fs::write(d.path().join("paper.jar"), "jar").unwrap();
    assert!(
        check_server_dir(d.path(), &l)
            .unwrap_err()
            .to_string()
            .contains("eula=true")
    );
    std::fs::write(d.path().join("eula.txt"), "#c\neula=false\n").unwrap();
    assert!(check_server_dir(d.path(), &l).is_err());
    std::fs::write(d.path().join("eula.txt"), "#c\neula=true\n").unwrap();
    check_server_dir(d.path(), &l).unwrap();
    // Paper must listen on the game port: the slot forwards nothing else.
    let props = d.path().join("server.properties");
    std::fs::write(&props, "motd=x\nserver-port=25565\n").unwrap();
    check_server_dir(d.path(), &l).unwrap();
    std::fs::write(&props, "motd=x\nserver-port = 25566\n").unwrap();
    let e = check_server_dir(d.path(), &l).unwrap_err();
    assert!(e.to_string().contains("server-port=25566"), "{e}");
    // Velocity is a proxy: no EULA to accept.
    let v = tempfile::tempdir().unwrap();
    std::fs::write(v.path().join("paper.jar"), "jar").unwrap();
    let mut proxy = launch();
    proxy.server = propel_proto::guest::GuestServer::Velocity;
    check_server_dir(v.path(), &proxy).unwrap();
    proxy.server = propel_proto::guest::GuestServer::Fabric;
    assert!(check_server_dir(v.path(), &proxy).is_err(), "Fabric needs it");
}

#[cfg(unix)]
#[test]
fn staging_copies_the_tree_and_adds_the_launch_config() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir_all(src.join("plugins")).unwrap();
    std::fs::write(src.join("plugins/a.jar"), "a").unwrap();
    std::os::unix::fs::symlink("plugins/a.jar", src.join("link")).unwrap();
    let staging = d.path().join("staging");
    let mut l = launch();
    l.network = LaunchNetwork {
        egress: LaunchEgress::Nat,
        dns: vec!["1.1.1.1".parse().unwrap()],
        ..LaunchNetwork::default()
    };
    stage_server(&src, &staging, &l).unwrap();
    assert_eq!(
        std::fs::read_to_string(staging.join("plugins/a.jar")).unwrap(),
        "a"
    );
    assert_eq!(
        std::fs::read_link(staging.join("link")).unwrap(),
        Path::new("plugins/a.jar")
    );
    let back = LaunchConfig::parse(&std::fs::read(staging.join(LAUNCH_PATH)).unwrap()).unwrap();
    assert_eq!(back, l);
    // The source is untouched.
    assert!(!src.join(".propel").exists());
    // A missing source fails with cp's message.
    let e = stage_server(&d.path().join("nope"), &d.path().join("s2"), &l).unwrap_err();
    assert!(e.to_string().contains("cp -a"), "{e}");
}

#[test]
fn building_an_image_validates_first() {
    let d = tempfile::tempdir().unwrap();
    let mut bad = launch();
    bad.vm.run_mib = 1;
    let e = build_server_image(d.path(), &d.path().join("x.ext4"), GuestMode::Run, &bad).unwrap_err();
    assert!(e.to_string().contains("vm.run_mib"), "{e}");
    let e = build_server_image(d.path(), &d.path().join("x.ext4"), GuestMode::Run, &launch()).unwrap_err();
    assert!(e.to_string().contains("paper.jar is missing"), "{e}");
}

/// Real `mke2fs` + `e2fsck` when e2fsprogs is installed (Linux CI; Homebrew keeps it off PATH).
#[test]
fn builds_a_real_image_and_fscks_it() {
    let tools = ["mke2fs", "e2fsck", "debugfs"];
    if tools.iter().any(|t| crate::tool::e2fsprogs(t).is_err()) {
        let e = read_launch(Path::new("/nonexistent.ext4")).unwrap_err();
        assert!(
            matches!(e, PropelError::EnvUnsupported { .. } | PropelError::Internal(_)),
            "{e:?}"
        );
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("srv");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("paper.jar"), vec![7u8; 4096]).unwrap();
    std::fs::write(src.join("eula.txt"), "eula=true\n").unwrap();
    let img = d.path().join("server.ext4");
    let mib = build_server_image(&src, &img, GuestMode::Run, &launch()).unwrap();
    assert_eq!(std::fs::metadata(&img).unwrap().len(), mib << 20);
    assert!(!img.with_extension("staging").exists(), "staging is removed");
    assert_eq!(fsck(&img).unwrap(), 0);
    // The launch config reads back without mounting.
    assert_eq!(read_launch(&img).unwrap(), launch());
    // An ext4 image without one is an argument error that says so.
    let empty = d.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let bare = d.path().join("bare.ext4");
    crate::tool::e2fs(
        "mke2fs",
        &crate::tool::mke2fs_args(&mke2fs_options(), &empty, &bare, 8),
        &[0],
    )
    .unwrap();
    let e = read_launch(&bare).unwrap_err();
    assert!(e.to_string().contains("has no valid /.propel/launch.json"), "{e}");
    std::fs::write(&img, b"not ext4").unwrap();
    assert!(fsck(&img).is_err());
}

fn boot_failure_of(line: &str) -> PropelError {
    PropelError::BootFailed {
        message: "snapshot.warmup_join: no answer".into(),
        log_tail: vec![line.into()],
    }
}

#[test]
fn tails_and_failure_classification() {
    let d = tempfile::tempdir().unwrap();
    assert!(tail(&d.path().join("none"), 3).is_empty());
    std::fs::write(d.path().join("serial.log"), "a\nb\nc\n").unwrap();
    assert_eq!(tail(&d.path().join("serial.log"), 2), ["b", "c"]);
    // Only the window at the end is read, and the line it cuts is dropped.
    std::fs::write(d.path().join("big"), "first-long-line\nx\ny\n").unwrap();
    assert_eq!(tail_within(&d.path().join("big"), 10, 6), ["x", "y"]);
    assert_eq!(tail_within(&d.path().join("big"), 10, 1 << 20).len(), 3);
    std::fs::write(d.path().join("fc.log"), "[warn] x\n").unwrap();
    match boot_failure("boom".into(), d.path(), &["\x1b[31mcrash\x1b[m".into()]) {
        PropelError::BootFailed { message, log_tail } => {
            assert_eq!(message, "boom");
            assert_eq!(
                log_tail,
                [
                    "fc: [warn] x",
                    "serial: a",
                    "serial: b",
                    "serial: c",
                    "paper: crash"
                ]
            );
            // Whose each line is needn't be told by what it begins with.
            let details = PropelError::BootFailed { message, log_tail }.details().unwrap();
            assert_eq!(details["server_log"], serde_json::json!(["crash"]));
            assert_eq!(details["log_tail"].as_array().unwrap().len(), 5);
            assert!(details.get("lacked_memory").is_none());
        }
        other => panic!("{other:?}"),
    }
    std::fs::write(d.path().join("fc.log"), "Received KVM_EXIT_FAIL_ENTRY signal\n").unwrap();
    let e = boot_failure("boom".into(), d.path(), &[]);
    assert!(matches!(e, PropelError::InfraKvmEntryFailed { .. }), "{e:?}");
}

/// What the console of a VM says, and what comes of it.
#[test]
fn a_server_that_ended_for_lack_of_memory_says_so_and_nothing_else_does() {
    let d = tempfile::tempdir().unwrap();
    let says = |lines: &[&str]| {
        let mut lines: String = lines
            .iter()
            .map(|l| format!("propel-guest-init: {l}\r\n"))
            .collect();
        lines += "[server] a plugin: the server ran out of memory: ha\r\n[server] the server is up\r\n";
        std::fs::write(d.path().join("serial.log"), lines).unwrap();
    };
    let failed = |e: PropelError| match e {
        PropelError::BootFailed { message, log_tail } => (message, log_tail),
        e => panic!("{e:?}"),
    };
    let boom = || failed(boot_failure("boom".into(), d.path(), &["x".into()])).0;
    let full = "its Java heap (-Xmx512M) is full";
    let noted = format!("the server logged that {full}");
    let died = format!("the server ran out of memory: {full}");
    let more = "set a larger `memory_mib` under [vm] in propel.toml";
    let or_heap = "(or `heap` under [java], if you set it)";
    let late = PropelError::Internal("no answer".into());

    // What a program goes by.
    let lacked = |e: &PropelError| e.details().is_some_and(|d| d["lacked_memory"] == true);

    // It was ended for it, or ended with its heap full before it was up: that is the reason.
    let killed = "the server ran out of memory: it has 1024 MiB";
    for (console, why) in [
        (
            vec![killed, "the JVM exited with 137"],
            format!("{killed}; {more}"),
        ),
        (
            vec![&*noted, "the JVM exited with 1", &died],
            format!("{died}; {more} {or_heap}"),
        ),
        (vec!["the server is up", killed], format!("{killed}; {more}")),
    ] {
        says(&console);
        assert_eq!(boom(), why);
        assert!(lacked(&boot_failure("boom".into(), d.path(), &[])));
        for (e, logged) in [
            (late.clone(), 0),
            (boot_failure_of("x"), 1),
            // One that has the tails already gets no second ones.
            (boot_failure("boom".into(), d.path(), &["x".into()]), 1),
        ] {
            let (message, tail) = failed(explained(e, d.path()));
            assert_eq!(message, why);
            assert_eq!(tail.iter().filter(|l| *l == "paper: x").count(), logged);
            assert_eq!(tail.len(), console.len() + 2 + logged, "{tail:?}");
        }
        // But not of a stop, or of what the recipe asked to fail at.
        let known = known_failure("stopped (cancelled) during boot".into(), d.path(), &[]);
        assert_eq!(failed(known).0, "stopped (cancelled) during boot");
    }

    // One that just exited, as its first start was about to end.
    says(&["propel-guest-init: the JVM exited with 1"]);
    let (message, tail) = failed(explained_first_start(boot_failure_of("no answer"), d.path()));
    assert_eq!(
        message,
        "the server exited with 1 before the end of its first start: snapshot.warmup_join: no answer"
    );
    assert!(tail.contains(&"paper: no answer".to_owned()), "{tail:?}");

    // Its heap was full, but it ran on: what failed stays the reason.
    says(&[&noted]);
    let note = format!(" (its Java heap (-Xmx512M) was full before that; {more} {or_heap})");
    assert_eq!(boom(), format!("boom{note}"));
    let same = explained(boot_failure("boom".into(), d.path(), &[]), d.path());
    assert_eq!(failed(same).0, format!("boom{note}"), "said once");
    assert_eq!(
        explained(late.clone(), d.path()),
        PropelError::Internal(format!("no answer{note}"))
    );
    let e = explained(PropelError::timeout("the join", Duration::from_secs(3)), d.path());
    assert_eq!(
        e.to_string(),
        format!("timed out after 3 s waiting for the join{note}")
    );
    let not_matched = |lines: &[&str]| PropelError::ExpectNotMatched {
        expect: "created".into(),
        lines: lines.iter().map(|l| (*l).to_owned()).collect(),
    };
    assert_eq!(
        explained(not_matched(&["Unknown command"]), d.path()),
        not_matched(&["Unknown command", note.trim_start()])
    );
    for e in [
        late.clone(),
        PropelError::timeout("the join", Duration::ZERO),
        not_matched(&["Unknown command"]),
        boot_failure_of("x"),
    ] {
        assert!(!lacked(&e) && lacked(&explained(e, d.path())));
    }
    // Relabelled for an instance, it stays.
    #[cfg(unix)]
    assert!(lacked(&crate::vmm::restore_failure("boom".into(), d.path())));
    let other = PropelError::InvalidArgument("x".into());
    assert_eq!(explained(other.clone(), d.path()), other);

    // Its VM had hardly any memory left, and something else gave up first.
    says(&["the server is short of memory"]);
    let short = format!("boom (the server was short of memory before that; {more})");
    assert_eq!(boom(), short);
    let same = explained(boot_failure("boom".into(), d.path(), &[]), d.path());
    assert_eq!(failed(same).0, short, "said once");
    says(&["the server is short of memory", &noted]);
    assert_eq!(boom(), format!("boom{note}"), "the one that says more");

    // It exited in the middle of a step, which only knows that nobody answers any more.
    says(&["the server is up", "the JVM exited with 1"]);
    let gone = "the server exited with 1 before the snapshot: ";
    let (message, tail) = failed(explained(late.clone(), d.path()));
    assert_eq!(message, format!("{gone}{late}"));
    assert_eq!(tail.last().unwrap(), "serial: [server] the server is up");
    let (message, tail) = failed(explained(boot_failure_of("x"), d.path()));
    assert_eq!(
        message,
        format!("{gone}snapshot.warmup_join: no answer"),
        "without a second `boot failed`"
    );
    assert_eq!(tail.last().unwrap(), "paper: x");
    // Whoever knows that it exited has said so.
    assert_eq!(explained_exit(late.clone(), d.path()), late);
    // One that had lacked memory before.
    says(&["the server is short of memory", "the JVM exited with 1"]);
    let e = explained(boot_failure("boom".into(), d.path(), &[]), d.path());
    assert_eq!(failed(e).0, format!("{gone}{short}"), "said once");

    // The host's kernel ended the VM: the server's own lack isn't why, and more for it would be no help.
    says(&["the server is short of memory", &noted, killed]);
    let machine = format!("{} during boot", crate::oom::ENDED);
    let e = boot_failure(machine.clone(), d.path(), &[]);
    assert_eq!(explained(e.clone(), d.path()), e);
    assert!(!lacked(&e), "more memory for the server would make it worse");
    assert_eq!(failed(e).0, machine);

    // It came up all the same: nothing from before counts.
    let short = "the server is short of memory";
    says(&[&noted, short, &died, "the server is up", "flush: saved"]);
    assert_eq!(boom(), "boom");
    assert_eq!(explained(late.clone(), d.path()), late);
    says(&["starting"]);
    assert_eq!(boom(), "boom");
    assert_eq!(explained(late.clone(), d.path()), late);
}

#[test]
fn instance_dirs_are_found_by_their_vsock() {
    let d = tempfile::tempdir().unwrap();
    assert!(matches!(
        find_instance_dir(d.path(), None),
        Err(PropelError::NotFound { .. })
    ));
    assert!(matches!(
        find_instance_dir(&d.path().join("absent"), None),
        Err(PropelError::NotFound { .. })
    ));
    let a = d.path().join("a");
    std::fs::create_dir_all(&a).unwrap();
    assert!(
        find_instance_dir(d.path(), Some(&a))
            .unwrap_err()
            .to_string()
            .contains("no v.sock")
    );
    std::fs::write(a.join("v.sock"), "").unwrap();
    std::fs::create_dir_all(d.path().join("stale")).unwrap();
    assert_eq!(find_instance_dir(d.path(), None).unwrap(), a);
    assert_eq!(find_instance_dir(d.path(), Some(&a)).unwrap(), a);
    let b = d.path().join("b");
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(b.join("v.sock"), "").unwrap();
    assert!(
        find_instance_dir(d.path(), None)
            .unwrap_err()
            .to_string()
            .contains("2 instances")
    );
}

#[test]
fn retired_sockets_hide_a_kept_instance_dir() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("a");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::write(a.join("v.sock"), "").unwrap();
    std::fs::write(a.join("api.sock"), "").unwrap();
    std::fs::write(a.join("serial.log"), "kept").unwrap();
    assert_eq!(find_instance_dir(d.path(), None).unwrap(), a);
    retire_sockets(&a);
    assert!(!a.join("api.sock").exists());
    assert!(a.join("serial.log").exists(), "the logs stay");
    assert!(matches!(
        find_instance_dir(d.path(), None),
        Err(PropelError::NotFound { .. })
    ));
    retire_sockets(&a); // idempotent
}

#[test]
fn ids_and_millisecond_rounding() {
    let id = debug_instance_id();
    assert!(id.starts_with(&format!("dbg-{}-", std::process::id())), "{id}");
    assert!(is_debug_id(&id));
    assert!(
        !["dbg-", "dbg-1", "dbg-1-x", "dbg-x-1", "dbug-1-1"]
            .into_iter()
            .any(is_debug_id)
    );
    assert_eq!(ms(Duration::from_micros(1234)), 1.234);
    assert_eq!(Timings::default().done_ms, None);
}

// Windows installs no handler: a raised SIGTERM ends the test process there.
#[cfg(unix)]
#[test]
fn stop_signals_set_the_flag() {
    install_stop_signals();
    assert!(!stop_requested());
    // SAFETY: signalling ourselves; the handler only stores a flag.
    unsafe { libc::raise(libc::SIGTERM) };
    assert!(stop_requested());
    STOP.store(false, std::sync::atomic::Ordering::SeqCst);
}

#[test]
fn a_stop_names_the_step_it_ended() {
    // The flag is process-wide; only the not-requested path is safe to run beside other tests.
    if !stop_requested() {
        stop_checkpoint("before the bake").unwrap();
    }
    let e = stopped("before the bake");
    assert_eq!(e.code(), propel_proto::ErrorCode::BootFailed);
    // By a signal (`stop_signals_set_the_flag` may hold the process-wide flag), else a cancel.
    let m = e.to_string();
    assert!(
        m.contains("stopped by SIGINT/SIGTERM before the bake")
            || m.contains("stopped (cancelled) before the bake"),
        "{m}"
    );
}

#[test]
fn a_threads_cancel_flag_stops_only_its_own_operation() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let flag = Arc::new(AtomicBool::new(false));
    let inner = Arc::new(AtomicBool::new(true));
    with_cancel(flag.clone(), || {
        assert!(!cancelled());
        flag.store(true, Ordering::SeqCst);
        assert!(cancelled() && stop_requested());
        // Another thread doesn't see this thread's flag.
        assert!(!std::thread::spawn(cancelled).join().unwrap());
        if !STOP.load(Ordering::SeqCst) {
            let e = stop_checkpoint("before the bake").unwrap_err();
            assert!(
                e.to_string().contains("stopped (cancelled) before the bake"),
                "{e}"
            );
        }
        // Nested: the inner flag ends only what runs inside, the outer one all of it.
        flag.store(false, Ordering::SeqCst);
        with_cancel(inner.clone(), || assert!(cancelled()));
        assert!(!cancelled());
        inner.store(false, Ordering::SeqCst);
        with_cancel(inner.clone(), || {
            assert!(!cancelled() && Arc::ptr_eq(&current_cancel(), &inner));
            flag.store(true, Ordering::SeqCst);
            assert!(cancelled());
            flag.store(false, Ordering::SeqCst);
        });
        // A nested operation run under the current flag is cancelled with its caller.
        assert!(Arc::ptr_eq(&current_cancel(), &flag));
        with_cancel(current_cancel(), || {
            flag.store(true, Ordering::SeqCst);
            assert!(cancelled());
            flag.store(false, Ordering::SeqCst);
        });
    });
    assert!(!cancelled(), "the flag goes with the operation");
    // None: a flag nothing sets.
    assert!(!current_cancel().load(Ordering::SeqCst));
}
