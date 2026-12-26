//! [`load`] against the real guest code ([`propel_guest_init::testkit`]) with a scripted agent, and
//! against a guest that isn't what it should be.

use super::*;
use propel_guest_init::testkit::{FakeVm, fake_vm, load_agent};
use propel_proto::ErrorCode;
use propel_proto::vsock::{encode_connect_reply, read_handshake_line};
use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

const TIMEOUT: Duration = Duration::from_secs(20);
const IN_USE: super::Server = super::Server::InUse;

fn go_on() -> Result<()> {
    Ok(())
}

/// A VM whose server directory exists.
fn vm() -> FakeVm {
    let vm = fake_vm(0, 0, false, "");
    std::fs::create_dir(vm.dir.path().join("server")).unwrap();
    vm
}

/// `body`, bound for `dest`.
fn file(dir: &Path, dest: &str, body: &[u8]) -> PluginFile {
    let sha256 = Sha256Hex::of(body);
    let path = dir.join(sha256.to_string());
    std::fs::write(&path, body).unwrap();
    PluginFile {
        dest: dest.into(),
        sha256,
        path,
        bytes: body.len() as u64,
    }
}

/// What [`LoadError`] says of a load, and the API's code for it.
fn facts(e: &LoadError) -> (bool, bool, ErrorCode) {
    (e.changed, e.theirs, e.error.code())
}

#[test]
fn the_server_gets_the_files_and_loads_the_plugins() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    // More than one write's worth.
    let jar: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
    let want = jar.clone();
    load_agent(&vm.guest.paths.load_socket, move |dir| {
        assert_eq!(std::fs::read(dir.join("plugins/A.jar")).unwrap(), want);
        assert_eq!(
            std::fs::read(dir.join("plugins/A/config.yml")).unwrap(),
            b"x: 1\n"
        );
        assert_eq!(std::fs::read(dir.join("plugins/A/empty")).unwrap(), b"");
        "loaded\tA\t1.0\nunlike\tA\tA makes land\tB\noff\tShop\nproblem\t[A] no database\nok\n".into()
    });
    let files = [
        file(d.path(), "plugins/A.jar", &jar),
        file(d.path(), "plugins/A/config.yml", b"x: 1\n"),
        file(d.path(), "plugins/A/empty", b""),
    ];
    let before = vm.guest.logs.end();
    let l = load(&vm.uds, IN_USE, &files, TIMEOUT, go_on).unwrap();
    assert_eq!(
        l.plugins,
        [LoadedPlugin {
            name: "A".into(),
            version: "1.0".into()
        }]
    );
    assert_eq!(l.problems, ["[A] no database"]);
    let land = Unlike {
        plugin: "A".into(),
        what: "A makes land".into(),
        beside: vec!["B".into()],
    };
    assert_eq!((l.unlike, l.off), (vec![land], vec!["Shop".to_owned()]));
    assert_eq!(l.log_offset, before);
}

#[test]
fn a_server_says_which_plugins_it_runs() {
    let vm = vm();
    let e = running(&vm.uds, go_on).unwrap_err();
    assert_eq!(e.code(), ErrorCode::EnvUnsupported, "no agent: {e}");
    load_agent(&vm.guest.paths.load_socket, |dir| {
        assert!(dir.is_dir() && !dir.join("plugins").exists(), "nothing to load");
        "loaded\tShop\t2\nshared\tbuy\tShop\talias Mall\tdeclared Shop\nok\n".into()
    });
    let l = running(&vm.uds, go_on).unwrap();
    let names: Vec<_> = l.plugins.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["Shop"]);
    assert_eq!(
        (l.shared[0].command.as_str(), l.shared[0].has.as_str()),
        ("buy", "Shop")
    );
    assert_eq!(l.shared[0].of["Mall"], "alias");
}

#[test]
fn a_refusal_is_the_plugins_doing_and_leaves_the_server_as_it_was() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let jar = file(d.path(), "plugins/A.jar", b"jar");
    load_agent(&vm.guest.paths.load_socket, |_| {
        "refused\tA needs B, which isn't there\tA\n".into()
    });
    let e = load(&vm.uds, IN_USE, &[jar], TIMEOUT, go_on).unwrap_err();
    assert_eq!(facts(&e), (false, true, ErrorCode::InvalidArgument));
    assert_eq!(e.plugin.as_deref(), Some("A"));
    assert!(e.error.to_string().contains("A needs B, which isn't there"));
    // By the host alone.
    let yml = file(d.path(), "plugins/A/config.yml", b"");
    let e = load(Path::new("/nonexistent"), IN_USE, &[yml], TIMEOUT, go_on).unwrap_err();
    assert_eq!(facts(&e), (false, true, ErrorCode::InvalidArgument));
    assert!(e.is_refusal() && e.error.to_string().contains("no plugin"));
}

#[test]
fn what_changes_nothing_and_isnt_the_plugins_doing() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let mut jar = [file(d.path(), "plugins/A.jar", b"jar")];
    let run = |jar: &[PluginFile]| load(&vm.uds, IN_USE, jar, TIMEOUT, go_on).unwrap_err();
    // A server without the agent.
    let e = run(&jar);
    assert_eq!(facts(&e), (false, false, ErrorCode::EnvUnsupported));
    assert!(e.error.to_string().contains("no agent"), "{e:?}");
    load_agent(&vm.guest.paths.load_socket, |_| "unable\tstill starting\n".into());
    assert_eq!(facts(&run(&jar)), (false, false, ErrorCode::EnvUnsupported));
    // One that loads others at the time.
    let one = vm.guest.loading.lock().unwrap();
    let e = run(&jar);
    assert_eq!(facts(&e), (false, false, ErrorCode::Internal));
    assert!(e.error.to_string().contains("other plugins"), "{e:?}");
    drop(one);
    // A blob that isn't what its name says, or shorter than it was.
    let right = std::mem::replace(&mut jar[0].sha256, Sha256Hex::of(b"other"));
    let e = run(&jar);
    assert_eq!(facts(&e), (false, false, ErrorCode::Internal));
    assert!(e.error.to_string().contains("has sha256"), "{e:?}");
    (jar[0].sha256, jar[0].bytes) = (right, 9);
    assert_eq!(facts(&run(&jar)), (false, false, ErrorCode::Internal));
    // Pruned meanwhile.
    std::fs::remove_file(&jar[0].path).unwrap();
    assert_eq!(facts(&run(&jar)), (false, false, ErrorCode::Internal));
    // Nobody at all.
    jar[0].bytes = 3;
    let e = load(&d.path().join("v.sock"), IN_USE, &jar, TIMEOUT, go_on).unwrap_err();
    assert_eq!(facts(&e), (false, false, ErrorCode::Timeout));
}

#[test]
fn a_failure_carries_what_the_server_logged() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", b"jar")];
    let java = vm.guest.java.clone();
    let logs = vm.guest.logs.clone();
    load_agent(&vm.guest.paths.load_socket, move |_| {
        for i in 0..LOG_LINES {
            java.console(&format!("line {i}")).unwrap();
        }
        propel_guest_init::testkit::wait_for_line(&logs, "> line 99");
        "failed\tA did not enable: java.lang.IllegalStateException: x\tA\n".into()
    });
    let e = load(&vm.uds, IN_USE, &jar, TIMEOUT, go_on).unwrap_err();
    assert_eq!(e.plugin.as_deref(), Some("A"));
    assert_eq!(facts(&e), (true, true, ErrorCode::PluginLoadFailed));
    // Whatever made it fail may be over by the next time.
    assert!(!e.is_refusal());
    let PropelError::PluginLoadFailed { message, log_tail } = &e.error else {
        panic!("{e:?}")
    };
    assert_eq!(message, "A did not enable: java.lang.IllegalStateException: x");
    assert_eq!(log_tail.len(), LOG_LINES);
    assert!(log_tail.iter().any(|l| l.contains("> line 99")), "{log_tail:?}");
    assert!(e.error.details().unwrap()["log_tail"][0].is_string());
}

#[test]
fn a_server_that_hangs_or_ends_is_changed() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", b"jar")];
    let java = vm.guest.java.clone();
    let first = Cell::new(true);
    load_agent(&vm.guest.paths.load_socket, move |_| {
        if first.replace(false) {
            std::thread::sleep(Duration::from_millis(500));
        } else {
            java.console("stop").unwrap();
            java.wait_exit(Duration::from_secs(10)).unwrap();
        }
        String::new()
    });
    // Too slow is not for good.
    let e = load(&vm.uds, IN_USE, &jar, Duration::from_millis(300), go_on).unwrap_err();
    assert_eq!(facts(&e), (true, false, ErrorCode::PluginLoadFailed));
    assert!(e.error.to_string().contains("after 300ms"), "{e:?}");
    let e = load(&vm.uds, IN_USE, &jar, TIMEOUT, go_on).unwrap_err();
    assert_eq!(facts(&e), (true, true, ErrorCode::PluginLoadFailed));
    assert!(e.error.to_string().contains("exited with 0"), "{e:?}");
    // Nothing runs any more: there is nothing to change.
    let e = load(&vm.uds, IN_USE, &jar, TIMEOUT, go_on).unwrap_err();
    assert_eq!(facts(&e), (false, false, ErrorCode::GuestCrashed));
}

#[test]
fn an_abort_ends_the_wait() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", b"jar")];
    let cancelled = || PropelError::Internal("cancelled".into());
    // Before there is a guest to ask.
    let e = load(&d.path().join("v.sock"), IN_USE, &jar, TIMEOUT, || {
        Err(cancelled())
    })
    .unwrap_err();
    assert_eq!((e.error, e.changed, e.theirs), (cancelled(), false, false));

    // While the server loads them.
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let (end, ended) = std::sync::mpsc::channel::<()>();
    let loading = stop.clone();
    load_agent(&vm.guest.paths.load_socket, move |_| {
        loading.store(true, SeqCst);
        let _ = ended.recv();
        String::new()
    });
    let t = Instant::now();
    let abort = || match stop.load(SeqCst) {
        true => Err(cancelled()),
        false => Ok(()),
    };
    let e = load(&vm.uds, IN_USE, &jar, TIMEOUT, abort).unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!((e.error, e.changed, e.theirs), (cancelled(), true, false));
    drop(end);
}

/// How big the one plugin for a [`scripted`] guest is.
const JAR: usize = 300_000;

/// A guest that greets as it should, then answers `load_plugins` with `answers`: one at once, the others
/// when it has the plugin. An empty one is its end.
fn scripted(dir: &Path, answers: &[&str]) -> PathBuf {
    let answers: Vec<String> = answers.iter().map(|&a| a.into()).collect();
    let uds = dir.join(format!("{}.sock", crate::store::op_id()));
    let l = UnixListener::bind(&uds).unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        read_handshake_line(&mut s).unwrap();
        s.write_all(encode_connect_reply(1).as_bytes()).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let hello = "{\"id\":1,\"ok\":true,\"result\":{\"protocol\":1,\"init_version\":\"0\",\"mode\":\"run\",\"java\":{\"pid\":1,\"state\":\"running\"}}}";
        r.read_line(&mut String::new()).unwrap();
        s.write_all(format!("{hello}\n").as_bytes()).unwrap();
        r.read_line(&mut String::new()).unwrap();
        for (i, a) in answers.iter().enumerate() {
            if i == 1 {
                r.read_exact(&mut vec![0; JAR]).unwrap();
            }
            if a.is_empty() {
                return;
            }
            s.write_all(format!("{a}\n").as_bytes()).unwrap();
        }
        // Read until the host has gone.
        while r.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {}
    });
    uds
}

/// Names and texts of a guest, wherever it may put some, with what a terminal would act on.
#[test]
fn what_a_guest_says_is_plain_text() {
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", &[7; JAR])];
    let loaded = serde_json::json!({"id": 2, "ok": true, "result": {"loaded": {
        "plugins": [{"name": "\x1b[31mA", "version": "1\r"}],
        "problems": ["[A] \x1b]0;title\x07no\n database"],
        "shared": [{"command": "a\rb", "has": "A\x07", "of": {"A\x07": "x\x07"}}],
        "unlike": [{"plugin": "A\x1b[0m", "what": "\u{9b}2JA makes land", "beside": ["B\x07"]}],
        "off": ["Sh\x08op"],
        "load_ms": 1,
    }}});
    let uds = scripted(
        d.path(),
        &[r#"{"id":2,"event":"send","log_offset":5}"#, &loaded.to_string()],
    );
    let l = load(&uds, IN_USE, &jar, TIMEOUT, go_on).unwrap();
    let said = [
        &l.plugins[0].name,
        &l.plugins[0].version,
        &l.problems[0],
        &l.shared[0].command,
        &l.shared[0].has,
        l.shared[0].of.first_key_value().unwrap().0,
        &l.shared[0].of["A"],
        &l.unlike[0].plugin,
        &l.unlike[0].what,
        &l.unlike[0].beside[0],
        &l.off[0],
    ];
    assert!(!said.iter().any(|s| s.contains(char::is_control)), "{said:?}");
    assert_eq!(
        (l.plugins[0].name.as_str(), l.plugins[0].version.as_str()),
        ("A", "1")
    );
    assert_eq!((l.unlike[0].plugin.as_str(), l.off[0].as_str()), ("A", "Shop"));
    assert!(l.problems[0].ends_with("no database"), "{said:?}");
}

#[test]
fn a_guest_that_answers_otherwise() {
    const SEND: &str = r#"{"id":2,"event":"send","log_offset":5}"#;
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", &[7; JAR])];
    let run = |answers: &[&str]| {
        let uds = scripted(d.path(), answers);
        load(&uds, IN_USE, &jar, Duration::from_millis(600), go_on).unwrap_err()
    };
    let e = run(&[
        r#"{"id":2,"ok":false,"error":{"code":"unsupported","message":"a running Folia server can't"}}"#,
    ]);
    assert_eq!(facts(&e), (false, false, ErrorCode::EnvUnsupported));
    assert!(e.error.to_string().contains("Folia"));
    // These alone are too much: others may be less.
    let e = run(&[r#"{"id":2,"ok":false,"error":{"code":"no_room","message":"3 MiB are free"}}"#]);
    assert_eq!(facts(&e), (false, true, ErrorCode::EnvUnsupported));
    assert!(e.is_refusal() && !e.error.to_string().contains("guest: "));
    let e = run(&[r#"{"id":2,"event":"end"}"#]);
    assert_eq!(facts(&e), (false, false, ErrorCode::Internal));
    // It says nothing at all.
    assert_eq!(facts(&run(&[])), (false, false, ErrorCode::Timeout));

    // Once it has the files, nothing but its word means that the server is as it was.
    for changed in [
        r#"{"id":2,"event":"end"}"#,
        r#"{"id":2,"ok":true,"result":{"what":1}}"#,
        "no JSON",
    ] {
        let e = run(&[SEND, changed]);
        assert_eq!(facts(&e), (true, false, ErrorCode::PluginLoadFailed), "{e:?}");
    }
    for unchanged in [
        r#"{"id":2,"ok":false,"error":{"code":"internal","message":"x"}}"#,
        r#"{"id":2,"ok":true,"result":{"not_loaded":{"why":"x","changed":false,"theirs":false}}}"#,
    ] {
        let e = run(&[SEND, unchanged]);
        assert_eq!(facts(&e), (false, false, ErrorCode::Internal), "{e:?}");
    }
    // The VM ends without a word but the log's.
    let e = run(&[
        SEND,
        r#"{"id":2,"event":"log","offset":5,"next":9,"text":"A halts"}"#,
        "",
    ]);
    assert_eq!(facts(&e), (true, false, ErrorCode::PluginLoadFailed));
    assert_eq!(e.error.details().unwrap()["log_tail"][0], "A halts");
    // What it says is shown on terminals, and a plugin may have had a hand in it.
    const RED: &str = r"\u001b[31m";
    let failed = format!(
        r#"{{"id":2,"ok":true,"result":{{"not_loaded":{{"why":"{RED}A\r didn't","plugin":"{RED}A\r","changed":true,"theirs":true}}}}}}"#
    );
    let e = run(&[SEND, &failed]);
    let said = e.error.bare_message();
    assert_eq!(
        (said.as_str(), e.plugin.as_deref()),
        ("plugins failed to load: A didn't", Some("A"))
    );
    let error = format!(r#"{{"id":2,"ok":false,"error":{{"code":"internal","message":"{RED}no\r"}}}}"#);
    for answers in [&[error.as_str()][..], &[SEND, &error]] {
        let e = run(answers).error.bare_message();
        assert!(e.ends_with("no") && !e.contains(char::is_control), "{e:?}");
    }
    // Its log goes on and on: too many lines, or too long ones.
    let log = |text: &str| format!(r#"{{"id":2,"event":"log","offset":5,"next":9,"text":"{text}"}}"#);
    for (line, kept) in [(log("x"), LOG_LINES), (log(&"x".repeat(MAX_LOG / 2)), 2)] {
        let mut answers = vec![SEND];
        answers.resize(1000, &line);
        let e = run(&answers);
        assert_eq!(facts(&e), (true, false, ErrorCode::PluginLoadFailed));
        assert!(e.error.to_string().contains("had no end"), "{e:?}");
        assert_eq!(
            e.error.details().unwrap()["log_tail"].as_array().unwrap().len(),
            kept
        );
    }
}

#[test]
fn a_request_is_checked_before_its_blobs() {
    let req = |files: serde_json::Value| -> LoadPluginsRequest {
        serde_json::from_value(serde_json::json!({
            "plugins": [{"sha256": "0".repeat(64), "file_name": "A.jar"}], "files": files,
        }))
        .unwrap()
    };
    let file = |dest: &str| serde_json::json!({"sha256": "0".repeat(64), "dest": dest});
    let wanted = requested(&req(serde_json::json!([file("plugins/A/x.yml")]))).unwrap();
    assert_eq!(wanted[1].0, "plugins/A/x.yml");
    let many: Vec<_> = (0..plugins::MAX_FILES)
        .map(|i| file(&format!("plugins/A/{i}")))
        .collect();
    for (files, why) in [
        (serde_json::json!([file("ops.json")]), "isn't in plugins/"),
        (many.into(), "501 files"),
    ] {
        let e = requested(&req(files)).unwrap_err();
        assert_eq!(e.code(), ErrorCode::InvalidArgument);
        assert!(e.to_string().contains(why), "{e}");
    }
}

/// Its guest ends it if it starves. One that somebody uses is never ended for that.
#[test]
fn only_a_builds_server_is_looked_after_as_one_that_starts() {
    let vm = vm();
    load_agent(&vm.guest.paths.load_socket, |_| "loaded\tA\t1.0\nok\n".into());
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", b"jar")];
    vm.guest.watch.end();
    for (server, is_watched) in [(IN_USE, false), (super::Server::InABuild, true)] {
        load(&vm.uds, server, &jar, TIMEOUT, go_on).unwrap();
        assert_eq!(vm.guest.watch.end(), is_watched);
        running(&vm.uds, go_on).unwrap();
        assert!(!vm.guest.watch.end(), "it is only asked");
    }
}
