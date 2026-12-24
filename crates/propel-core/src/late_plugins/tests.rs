//! [`load`] against the real guest code ([`propel_guest_init::testkit`]) with a scripted agent, and
//! against a guest that isn't what it should be.

use super::*;
use propel_guest_init::testkit::{FakeVm, fake_vm, load_agent};
use propel_proto::ErrorCode;
use propel_proto::vsock::{encode_connect_reply, read_handshake_line};
use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;

const TIMEOUT: Duration = Duration::from_secs(20);

fn go_on() -> Result<()> {
    Ok(())
}

/// A VM whose server directory exists.
fn vm() -> FakeVm {
    let vm = fake_vm(0, 0, false, "");
    std::fs::create_dir(vm.dir.path().join("server")).unwrap();
    vm
}

/// `body` on the host's disk, bound for `dest`.
fn file(dir: &Path, dest: &str, body: &[u8]) -> PluginFile {
    let sha256 = Sha256Hex::of(body);
    let path = dir.join(sha256.to_string());
    std::fs::write(&path, body).unwrap();
    PluginFile {
        dest: dest.into(),
        sha256,
        path,
    }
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
        "loaded\tA\t1.0\nok\n".into()
    });
    let files = [
        file(d.path(), "plugins/A.jar", &jar),
        file(d.path(), "plugins/A/config.yml", b"x: 1\n"),
        file(d.path(), "plugins/A/empty", b""),
    ];
    let before = vm.guest.logs.end();
    let l = load(&vm.uds, &files, TIMEOUT, go_on).unwrap();
    assert_eq!(
        l.plugins,
        [LoadedPlugin {
            name: "A".into(),
            version: "1.0".into()
        }]
    );
    assert_eq!(l.log_offset, before);
}

#[test]
fn a_refusal_leaves_the_server_as_it_was() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let jar = file(d.path(), "plugins/A.jar", b"jar");
    load_agent(&vm.guest.paths.load_socket, |_| {
        "refused\tA needs B, which isn't there\n".into()
    });
    let e = load(&vm.uds, std::slice::from_ref(&jar), TIMEOUT, go_on).unwrap_err();
    assert_eq!(e, LoadError::Refused("A needs B, which isn't there".into()));
    assert!(e.is_the_plugins() && !e.changed_the_server());
    let e = PropelError::from(e);
    assert_eq!(e.code(), ErrorCode::InvalidArgument);

    // By the guest, which has another server at the time, and by the host alone.
    let one = vm.guest.loading.lock().unwrap();
    let e = load(&vm.uds, std::slice::from_ref(&jar), TIMEOUT, go_on).unwrap_err();
    assert!(
        matches!(&e, LoadError::Refused(why) if why.contains("other plugins")),
        "{e:?}"
    );
    drop(one);
    let yml = file(d.path(), "plugins/A/config.yml", b"");
    let e = load(Path::new("/nonexistent"), &[yml], TIMEOUT, go_on).unwrap_err();
    assert!(
        matches!(&e, LoadError::Refused(why) if why.contains("no plugin")),
        "{e:?}"
    );

    // A blob that isn't what its name says.
    let damaged = PluginFile {
        sha256: Sha256Hex::of(b"other"),
        ..jar
    };
    let e = load(&vm.uds, &[damaged], TIMEOUT, go_on).unwrap_err();
    assert!(
        matches!(&e, LoadError::Refused(why) if why.contains("has sha256")),
        "{e:?}"
    );
}

#[test]
fn a_failure_carries_what_the_server_logged() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", b"jar")];
    let java = vm.guest.java.clone();
    let logs = vm.guest.logs.clone();
    load_agent(&vm.guest.paths.load_socket, move |_| {
        for i in 0..LOG_TAIL {
            java.console(&format!("line {i}")).unwrap();
        }
        propel_guest_init::testkit::wait_for_line(&logs, "> line 99");
        "failed\tA did not enable: java.lang.IllegalStateException: x\n".into()
    });
    let e = load(&vm.uds, &jar, TIMEOUT, go_on).unwrap_err();
    assert!(e.is_the_plugins() && e.changed_the_server());
    let LoadError::Failed { message, log_tail } = &e else {
        panic!("{e:?}")
    };
    assert_eq!(message, "A did not enable: java.lang.IllegalStateException: x");
    assert_eq!(log_tail.len(), LOG_TAIL);
    assert!(log_tail.iter().any(|l| l.contains("> line 99")), "{log_tail:?}");
    let e = PropelError::from(e);
    assert_eq!(e.code(), ErrorCode::PluginLoadFailed);
    assert!(e.details().unwrap()["log_tail"][0].is_string());
}

#[test]
fn a_server_that_hangs_or_ends_failed_too() {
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
    let e = load(&vm.uds, &jar, Duration::from_millis(300), go_on).unwrap_err();
    assert!(
        matches!(&e, LoadError::Failed { message, .. } if message.contains("after 300 ms")),
        "{e:?}"
    );
    let e = load(&vm.uds, &jar, TIMEOUT, go_on).unwrap_err();
    assert!(
        matches!(&e, LoadError::Failed { message, .. } if message.contains("crashed")),
        "{e:?}"
    );
    // Nothing runs any more: that isn't the plugins' doing.
    let e = load(&vm.uds, &jar, TIMEOUT, go_on).unwrap_err();
    assert!(!e.is_the_plugins() && !e.changed_the_server(), "{e:?}");
    assert_eq!(PropelError::from(e).code(), ErrorCode::GuestCrashed);
}

#[test]
fn an_abort_ends_the_wait() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", b"jar")];
    let stop = || Err(PropelError::Internal("cancelled".into()));
    // Before there is a guest to ask.
    let e = load(&d.path().join("v.sock"), &jar, TIMEOUT, stop).unwrap_err();
    assert!(!e.is_the_plugins() && !e.changed_the_server());

    // While the server loads them.
    let (tx, rx) = std::sync::mpsc::channel();
    let (end, ended) = std::sync::mpsc::channel::<()>();
    load_agent(&vm.guest.paths.load_socket, move |_| {
        tx.send(()).unwrap();
        let _ = ended.recv();
        String::new()
    });
    let t = Instant::now();
    let abort = || match rx.try_recv() {
        Ok(()) => stop(),
        Err(_) => Ok(()),
    };
    let e = load(&vm.uds, &jar, TIMEOUT, abort).unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(!e.is_the_plugins() && e.changed_the_server(), "{e:?}");
    assert!(PropelError::from(e).to_string().contains("cancelled"));
    drop(end);
}

#[test]
fn what_isnt_the_plugins_doing_says_so() {
    let vm = vm();
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", b"jar")];
    // A server without the agent.
    let e = load(&vm.uds, &jar, TIMEOUT, go_on).unwrap_err();
    assert!(!e.is_the_plugins(), "{e:?}");
    assert!(PropelError::from(e).to_string().contains("no load agent"));
    // A blob that is gone.
    std::fs::remove_file(&jar[0].path).unwrap();
    let e = load(&vm.uds, &jar, TIMEOUT, go_on).unwrap_err();
    assert!(!e.is_the_plugins() && !e.changed_the_server(), "{e:?}");
    // Nobody at all.
    let jar = [file(d.path(), "plugins/A.jar", b"jar")];
    let e = load(&d.path().join("v.sock"), &jar, Duration::from_millis(50), go_on).unwrap_err();
    assert_eq!(PropelError::from(e).code(), ErrorCode::Timeout);
}

/// A guest that greets as it should, then answers `load_plugins` with `answers`: one at once, the next
/// after the first byte that follows.
fn scripted(dir: &Path, answers: &'static [&'static str]) -> PathBuf {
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
            if i > 0 {
                r.read_exact(&mut [0]).unwrap();
            }
            s.write_all(format!("{a}\n").as_bytes()).unwrap();
        }
        // Read until the host has gone.
        while r.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {}
    });
    uds
}

#[test]
fn a_guest_that_answers_otherwise() {
    let d = tempfile::tempdir().unwrap();
    let jar = [file(d.path(), "plugins/A.jar", &[7; 300_000])];
    let run = |answers| {
        load(
            &scripted(d.path(), answers),
            &jar,
            Duration::from_millis(600),
            go_on,
        )
        .unwrap_err()
    };
    const SEND: &str = r#"{"id":2,"event":"send","log_offset":5}"#;

    let old = run(&[
        r#"{"id":2,"ok":false,"error":{"code":"unsupported","message":"unknown op \"load_plugins\""}}"#,
    ]);
    assert!(!old.is_the_plugins());
    let e = PropelError::from(old);
    assert_eq!(e.code(), ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("build its snapshot again"), "{e}");
    let folia = run(&[
        r#"{"id":2,"ok":false,"error":{"code":"unsupported","message":"a running Folia server can't"}}"#,
    ]);
    let e = PropelError::from(folia);
    assert_eq!(
        (e.code(), e.to_string().contains("Folia")),
        (ErrorCode::EnvUnsupported, true)
    );

    let e = run(&[r#"{"id":2,"event":"end"}"#]);
    assert!(!e.changed_the_server(), "{e:?}");
    let e = run(&[SEND, r#"{"id":2,"event":"end"}"#]);
    assert!(e.changed_the_server() && !e.is_the_plugins(), "{e:?}");
    let e = run(&[SEND, r#"{"id":2,"ok":true,"result":{"what":1}}"#]);
    assert!(e.changed_the_server() && !e.is_the_plugins(), "{e:?}");
    let e = run(&[
        SEND,
        r#"{"id":2,"ok":false,"error":{"code":"internal","message":"x"}}"#,
    ]);
    assert!(e.changed_the_server() && !e.is_the_plugins(), "{e:?}");
    // It says nothing at all.
    let e = run(&[]);
    assert!(!e.changed_the_server(), "{e:?}");
    assert_eq!(PropelError::from(e).code(), ErrorCode::Timeout);
}
