//! The host client against the *real* guest servers (`propel-guest-init`'s control and STEP
//! code), joined by a fake Firecracker hybrid-vsock socket that speaks the `CONNECT`/`OK`
//! handshake exactly as Firecracker v1.18 does.

use super::*;
use propel_guest_init::testkit::{self, FakeVm};
use propel_proto::control::{HealthResult, JavaState};
use std::io::BufRead;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::Ordering;

/// The real LuckPerms line (ANSI inside the group name), replayed by the stand-in server.
const REAL_LP_LINE: &str = include_str!("../../tests/golden/mc/luckperms-5.5.71-creategroup-term-linux.log");

fn fake_vm(lag_ns: i64, refuse_first: u32, debug_exec: bool) -> FakeVm {
    testkit::fake_vm(lag_ns, refuse_first, debug_exec, REAL_LP_LINE)
}

/// For a call that only its timeout ends: `test` has it, and says why it ended if not as it should. All that comes
/// before the wait takes a moment, but on a busy machine that may be longer than a short timeout.
fn with_a_timeout(test: impl Fn(Duration) -> std::result::Result<(), String>) {
    let mut missed = Vec::new();
    for ms in [300, 3_000, 30_000] {
        match test(Duration::from_millis(ms)) {
            Ok(()) => return,
            Err(why) => missed.push(why),
        }
    }
    panic!("{missed:?}");
}

#[test]
fn connect_retries_until_the_guest_listens_then_hands_over_the_stream() {
    let vm = fake_vm(0, 5, true);
    let t = Instant::now();
    let (mut c, hello) = Control::connect(&vm.uds, Duration::from_secs(10)).unwrap();
    assert!(t.elapsed() >= CONNECT_RETRY * 5);
    assert_eq!(hello.protocol, PROTOCOL);
    assert_eq!(hello.java.state, JavaState::Running);
    let h: HealthResult = c.call(Op::Health, Duration::from_secs(5)).unwrap();
    assert_eq!(h.ov_upper_bytes, 0);
}

#[test]
fn connect_times_out_with_the_reason() {
    let d = tempfile::tempdir().unwrap();
    let e = connect(&d.path().join("v.sock"), 52, Duration::from_millis(30)).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::Timeout);
    for part in ["guest vsock port 52", "No such file"] {
        assert!(e.to_string().contains(part), "{e}");
    }
}

#[test]
fn a_listener_that_answers_garbage_is_a_reason_and_is_tried_again() {
    let d = tempfile::tempdir().unwrap();
    let uds = d.path().join("bad.sock");
    let l = UnixListener::bind(&uds).unwrap();
    std::thread::spawn(move || {
        let mut open = Vec::new();
        let answers = [&b"ERR nope\n"[..], b"ERR nope\n", b"OK 1073741824\n"];
        for (s, answer) in l.incoming().zip(answers) {
            let mut s = s.unwrap();
            s.read_exact(&mut [0; 11]).unwrap();
            s.write_all(answer).unwrap();
            open.push(s); // as a guest does: macOS sets no timeout on a connection whose other end is gone
        }
    });
    let e = try_connect(&uds, 52, Duration::from_secs(30), &|| Ok(())).unwrap_err();
    assert!(e.to_string().contains("unexpected vsock handshake line"), "{e}");
    connect(&uds, 52, Duration::from_secs(30)).unwrap();
}

/// What waits no longer must not take the fake VM along, for whoever asks it next.
#[test]
fn a_fake_vm_outlives_a_host_that_hears_no_answer() {
    let vm = fake_vm(0, 0, true);
    let mut gone = UnixStream::connect(&vm.uds).unwrap();
    gone.shutdown(std::net::Shutdown::Read).unwrap();
    gone.write_all(encode_connect(CONTROL_PORT).as_bytes()).unwrap();
    Control::connect(&vm.uds, Duration::from_secs(10)).unwrap();
}

#[test]
fn connect_with_stops_as_soon_as_abort_says_so() {
    let d = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let e = connect_with(
        &d.path().join("v.sock"),
        CONTROL_PORT,
        Duration::from_secs(10),
        Duration::from_millis(1),
        || Err(PropelError::Internal("the VM died".into())),
    )
    .unwrap_err();
    assert!(e.to_string().contains("the VM died"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(1));
}

/// It answers no more, and the caller learns why at once instead of at the end of its patience: at the
/// connection's handshake, or at the first request.
#[test]
fn a_call_to_a_guest_whose_vm_is_lost_ends_wherever_it_waits() {
    for answers in [&b""[..], b"OK 1073741824\n"] {
        let d = tempfile::tempdir().unwrap();
        let uds = d.path().join("v.sock");
        let l = UnixListener::bind(&uds).unwrap();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for mut s in l.incoming().flatten() {
                let _ = s.write_all(answers);
                open.push(s);
            }
        });
        let t = Instant::now();
        let lost = || t.elapsed() >= Duration::from_millis(50);
        let Err(e) = Control::connect_unless(&uds, Duration::from_secs(60), &lost) else {
            panic!("it never said hello");
        };
        assert!(e.to_string().contains("stopp"), "{e}");
        // An attempt that nobody ends takes 2 s.
        assert!(t.elapsed() < Duration::from_millis(1500), "{:?}", t.elapsed());
    }
}

#[test]
fn offset_to_counts_raw_bytes_not_the_cleaned_text() {
    let vm = fake_vm(0, 0, true);
    // `\r\n` and invalid UTF-8: the text is shorter or longer than the raw line.
    let r = console_exec(
        &vm.uds,
        "crlf",
        None,
        Duration::from_millis(250),
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(r.lines.len(), 2, "{:?}", r.lines);
    assert_eq!(r.offset_to, vm.guest.logs.end());
}

#[test]
fn drain_logs_pages_to_the_end() {
    let vm = fake_vm(0, 0, true);
    let (mut c, _) = Control::connect(&vm.uds, Duration::from_secs(5)).unwrap();
    let mut seen = Vec::new();
    let next = c
        .drain_logs(0, Duration::from_secs(5), |l| {
            seen.push(l.text);
            Ok(())
        })
        .unwrap();
    assert_eq!(next, vm.guest.logs.end());
    assert!(seen[0].contains("Done ("), "{seen:?}");
    let e = c
        .drain_logs(0, Duration::from_secs(5), |_| {
            Err(PropelError::Internal("stop".into()))
        })
        .unwrap_err();
    assert!(e.to_string().contains("stop"), "{e}");
}

#[test]
fn console_exec_matches_expect_only_after_stripping_ansi() {
    let vm = fake_vm(0, 0, true);
    let re = regex::Regex::new("ansicap was successfully created").unwrap();
    let r = console_exec(
        &vm.uds,
        "lp creategroup ansicap",
        Some(&re),
        Duration::from_millis(250),
        Duration::from_secs(10),
    )
    .unwrap();
    assert!(r.matched);
    assert_eq!(r.lines.len(), 1);
    assert!(
        r.lines[0].ends_with("[LP] ansicap was successfully created."),
        "{:?}",
        r.lines
    );
    assert_eq!(r.offset_to, vm.guest.logs.end());
    assert!(r.offset_from < r.offset_to);
}

#[test]
fn console_exec_without_expect_returns_on_idle() {
    let vm = fake_vm(0, 0, true);
    let t = Instant::now();
    let r = console_exec(
        &vm.uds,
        "hello",
        None,
        Duration::from_millis(200),
        Duration::from_secs(10),
    )
    .unwrap();
    assert!(!r.matched);
    assert_eq!(r.lines, ["[12:00:01 INFO]: > hello", "[12:00:01 INFO]: second"]);
    assert!(t.elapsed() < Duration::from_secs(5));
    // The first line gets longer than the idle period: a server just restored may need it.
    let r = console_exec(
        &vm.uds,
        "late",
        None,
        Duration::from_millis(50),
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(r.lines, ["[12:00:01 INFO]: late"]);
    // A line that logs nothing returns empty after that, or at the timeout.
    let t = Instant::now();
    let r = console_exec(
        &vm.uds,
        "quiet",
        None,
        Duration::from_millis(50),
        Duration::from_secs(10),
    )
    .unwrap();
    assert!(r.lines.is_empty());
    assert!(t.elapsed() >= Duration::from_millis(EXEC_FIRST_LINE_MS));
    assert_eq!(r.offset_to, r.offset_from);
}

#[test]
fn console_exec_reports_an_unmatched_expect_with_the_lines() {
    let re = regex::Regex::new("never").unwrap();
    with_a_timeout(|timeout| {
        let vm = fake_vm(0, 0, true);
        let e = console_exec(&vm.uds, "hello", Some(&re), Duration::from_millis(50), timeout).unwrap_err();
        match &e {
            PropelError::ExpectNotMatched { lines, .. } if lines.len() == 2 => Ok(()),
            _ => Err(format!("{e:?}")),
        }
    });
}

#[test]
fn console_exec_after_the_jvm_exits_is_guest_crashed() {
    let vm = fake_vm(0, 0, true);
    let _ = console_exec(
        &vm.uds,
        "stop",
        None,
        Duration::from_millis(50),
        Duration::from_secs(5),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while vm.guest.java.running_pid().is_some() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let e = console_exec(
        &vm.uds,
        "hello",
        None,
        Duration::from_millis(50),
        Duration::from_secs(5),
    )
    .unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::GuestCrashed);
    // A follow on an exited JVM ends with `end` once drained.
    let (mut c, _) = Control::connect(&vm.uds, Duration::from_secs(5)).unwrap();
    let mut n = 0;
    assert!(
        c.follow(
            0,
            || Some(Duration::from_secs(5)),
            |_, _| {
                n += 1;
                true
            }
        )
        .unwrap()
    );
    assert!(n >= 1);
}

#[test]
fn console_lines_sends_every_line_on_one_connection_and_reports_each() {
    let vm = fake_vm(0, 0, true);
    let lines = [
        "hello".to_owned(),
        "minecraft:transfer localhost 25600 Steve".to_owned(),
    ];
    let r = console_lines(&vm.uds, &lines, Instant::now() + Duration::from_secs(5)).unwrap();
    assert!(r.iter().all(Result::is_ok), "{r:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (mut c, _) = Control::connect(&vm.uds, Duration::from_secs(5)).unwrap();
        let logs = c.logs(0, 1 << 20, Duration::from_secs(5)).unwrap();
        let text: Vec<String> = logs.lines.into_iter().map(|l| l.text).collect();
        if text
            .iter()
            .any(|l| l.ends_with("> minecraft:transfer localhost 25600 Steve"))
        {
            assert!(text.iter().any(|l| l.ends_with("> hello")), "{text:?}");
            break;
        }
        assert!(Instant::now() < deadline, "{text:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Once the JVM is gone each line fails on its own; no guest at all fails the call.
    let _ = console_lines(
        &vm.uds,
        &["stop".to_owned()],
        Instant::now() + Duration::from_secs(5),
    );
    while vm.guest.java.running_pid().is_some() {
        assert!(Instant::now() < deadline + Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let r = console_lines(&vm.uds, &lines, Instant::now() + Duration::from_secs(5)).unwrap();
    assert_eq!(r.len(), 2);
    assert!(
        r.iter()
            .all(|r| r.as_ref().unwrap_err().code() == propel_proto::ErrorCode::GuestCrashed)
    );
    let gone = vm.uds.with_extension("gone");
    assert!(console_lines(&gone, &lines, Instant::now() + Duration::from_millis(100)).is_err());
}

/// A relay to `real` that passes the vsock handshake and the hello through, then swallows every
/// request: a guest whose console is wedged.
fn wedged_after_hello(real: &Path, dir: &Path) -> std::path::PathBuf {
    let uds = dir.join("wedged.sock");
    let l = UnixListener::bind(&uds).unwrap();
    let real = real.to_path_buf();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let real = real.clone();
            std::thread::spawn(move || {
                let mut up = UnixStream::connect(&real).unwrap();
                let mut to_host = c.try_clone().unwrap();
                let mut from_up = up.try_clone().unwrap();
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from_up, &mut to_host);
                });
                let mut r = BufReader::new(c);
                for _ in 0..2 {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    up.write_all(line.as_bytes()).unwrap();
                }
                let _ = std::io::copy(&mut r, &mut std::io::sink());
            });
        }
    });
    uds
}

#[test]
fn console_lines_share_one_deadline_and_stop_after_a_timeout() {
    let vm = fake_vm(0, 0, true);
    let d = tempfile::tempdir().unwrap();
    let uds = wedged_after_hello(&vm.uds, d.path());
    let lines = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
    with_a_timeout(|timeout| {
        let t = Instant::now();
        let r = console_lines(&uds, &lines, t + timeout).map_err(|e| e.to_string())?;
        let took = t.elapsed();
        assert_eq!(r.len(), 3);
        let said: Vec<_> = r.iter().map(|r| r.as_ref().unwrap_err()).collect();
        assert!(said.iter().all(|e| e.code() == propel_proto::ErrorCode::Timeout));
        let waits = ["reply to `console`", "the console lines", "the console lines"];
        let is_so = said.iter().zip(waits).all(|(e, w)| e.to_string().contains(w));
        // One line's wait, not one per line.
        match is_so && took >= timeout * 5 / 6 && took < timeout * 3 {
            true => Ok(()),
            false => Err(format!("{took:?} of {timeout:?}: {said:?}")),
        }
    });
    // A deadline already past sends nothing.
    if let Ok(r) = console_lines(&vm.uds, &lines, Instant::now()) {
        assert!(r.iter().all(Result::is_err), "{r:?}");
    }
}

#[test]
fn shell_exec_runs_and_is_refused_without_debug_exec() {
    let vm = fake_vm(0, 0, true);
    let r = shell_exec(
        &vm.uds,
        &["sh".into(), "-c".into(), "echo hi; exit 2".into()],
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!((r.status, r.stdout.as_str()), (2, "hi\n"));
    let vm = fake_vm(0, 0, false);
    let e = shell_exec(&vm.uds, &["true".into()], Duration::from_secs(5)).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("debug_exec"), "{e}");
}

#[test]
fn step_clock_applies_the_offset_and_corrects_a_late_first_step() {
    let day = 86_400_000_000_000i64;
    // The clocks are compared as the answers come. On a busy machine one may come so late that it says nothing.
    let in_time = |lag, clock, inject| {
        let tries = (0..20).map(|_| {
            let vm = fake_vm(lag, 0, true);
            let r = step_clock(&vm.uds, clock, inject, Duration::from_secs(5)).unwrap();
            (r, vm)
        });
        let near = |ns: i64| ns.abs() < STEP_TOLERANCE_NS;
        let mut tries = tries.filter(|(r, _)| near(r.guest_wall_delta_ns) && near(r.first_delta_ns + lag));
        tries.next().expect("the guest's clock is never right")
    };
    // On time: one step.
    let (r, _vm) = in_time(0, GuestClock::Host { offset_ns: day }, true);
    assert_eq!(r.steps, 1);
    assert_eq!(r.rng_injected, 32);
    assert_eq!(r.first.inject, 32);
    assert!((r.last.rt_after - (realtime_ns() + day)).abs() < 5_000_000_000);
    assert!(r.first.rt_before < realtime_ns());
    // 400 ms late (nested-virt lag): a second, exact step.
    let (r, vm) = in_time(400_000_000, GuestClock::new(ClockFrom::Host, 0), false);
    assert_eq!((r.steps, r.rng_injected), (2, 0));
    assert_eq!(vm.clock.steps.load(Ordering::SeqCst), 2);
    assert!(needs_second_step(
        &r.first,
        r.first.rt_after + STEP_TOLERANCE_NS + 1
    ));
    assert!(!needs_second_step(&r.first, r.first.rt_after + STEP_TOLERANCE_NS));
}

#[test]
fn a_guest_goes_on_from_the_snapshots_time() {
    // However late the guest, nothing is stepped and nothing corrected.
    let vm = fake_vm(400_000_000, 0, true);
    let r = step_clock(
        &vm.uds,
        GuestClock::new(ClockFrom::Snapshot, 0),
        true,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!((r.steps, r.rng_injected), (1, 32));
    assert_eq!(r.last.rt_after, r.first.rt_before, "the clock is the snapshot's");
    assert_eq!(r.target_ns, r.last.rt_after);
    let behind = realtime_ns() - r.last.rt_after;
    assert!(
        (r.offset_ns + behind).abs() < 1_000_000_000,
        "{} {behind}",
        r.offset_ns
    );
    assert!(r.offset_ns < 0);
}

#[test]
fn step_failures_are_step_failed() {
    let d = tempfile::tempdir().unwrap();
    let uds = d.path().join("v.sock");
    let l = UnixListener::bind(&uds).unwrap();
    std::thread::spawn(move || {
        let replies = [
            "ERR bad request\n",
            "READY rc=1 inject=0 inject_err=0 rt_before=1 rt_after=1 mono_before=1 mono_after=1 boottime=1 ur0=00000000000000000000000000000000 ur1=00000000000000000000000000000000\n",
            "garbage\n",
        ];
        for (s, reply) in l.incoming().flatten().zip(replies) {
            let mut s = s;
            let mut b = [0u8; 11];
            s.read_exact(&mut b).unwrap();
            s.write_all(b"OK 1\n").unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            s.write_all(reply.as_bytes()).unwrap();
        }
    });
    for want in ["guest answered ERR bad request", "errno 1", "step codec"] {
        let e = step_clock(&uds, GuestClock::Snapshot, false, Duration::from_secs(5)).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::StepFailed);
        assert!(e.to_string().contains(want), "{want}: {e}");
    }
}

#[test]
fn control_errors_map_to_propel_codes() {
    use propel_proto::ErrorCode as E;
    for (code, want) in [
        (ControlErrorCode::Timeout, E::Timeout),
        (ControlErrorCode::BadRequest, E::InvalidArgument),
        (ControlErrorCode::ExecDisabled, E::EnvUnsupported),
        (ControlErrorCode::JavaNotRunning, E::GuestCrashed),
        (ControlErrorCode::ProtocolMismatch, E::VersionMismatch),
        (ControlErrorCode::Unsupported, E::Internal),
        (ControlErrorCode::FlushFailed, E::FlushFailed),
        (ControlErrorCode::Internal, E::Internal),
    ] {
        let e = control_error(ControlError {
            code,
            message: "m".into(),
        });
        assert_eq!(e.code(), want, "{code:?}");
    }
}

#[test]
fn call_times_out_and_unsupported_ops_are_errors() {
    let vm = fake_vm(0, 0, true);
    let (mut c, _) = Control::connect(&vm.uds, Duration::from_secs(5)).unwrap();
    let e = c
        .call::<serde_json::Value>(Op::Flush { timeout_ms: 0 }, Duration::from_secs(5))
        .unwrap_err();
    assert!(e.to_string().contains("needs a durable volume"), "{e}");
    // A server that never answers.
    let (a, _b) = UnixStream::pair().unwrap();
    let mut c = Control::on(a).unwrap();
    let e = c
        .call::<serde_json::Value>(Op::Health, Duration::from_millis(30))
        .unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::Timeout);
    assert!(e.to_string().contains("reply to `health`"), "{e}");
    // One that hangs up, and one that sends garbage.
    let (a, b) = UnixStream::pair().unwrap();
    drop(b);
    let e = Control::on(a)
        .unwrap()
        .call::<serde_json::Value>(Op::Health, Duration::from_secs(1))
        .unwrap_err();
    assert!(e.to_string().contains("closed the control channel"), "{e}");
    let (a, mut b) = UnixStream::pair().unwrap();
    b.write_all(b"{not json}\n").unwrap();
    let e = Control::on(a)
        .unwrap()
        .call::<serde_json::Value>(Op::Health, Duration::from_secs(1))
        .unwrap_err();
    assert!(e.to_string().contains("guest sent"), "{e}");
}

#[test]
fn mds_set_pushes_the_instance_and_metadata_into_the_guest() {
    let vm = fake_vm(0, 0, false);
    let inst = propel_proto::mds::MdsInstance {
        id: "ins_a".into(),
        name: Some("a".into()),
        snapshot: "snp_a".into(),
        snapshot_name: Some("lobby".into()),
        slot: Some(3),
        created_at: "2026-12-12T00:00:00Z".into(),
    };
    let meta = serde_json::json!({"team": "red"});
    let v = mds_set(
        &vm.uds,
        4,
        inst.clone(),
        meta.clone(),
        Duration::from_secs(5),
        go_on,
    )
    .unwrap();
    assert_eq!(v, 4);
    let s = vm.mds.snapshot();
    assert_eq!(
        (s.version, s.instance.as_ref(), &*s.metadata),
        (4, Some(&inst), &meta)
    );
    // The guest refuses version 0 ("never set"): invalid_argument.
    let e = mds_set(&vm.uds, 0, inst, meta, Duration::from_secs(5), go_on).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument, "{e}");
    assert_eq!(vm.mds.snapshot().version, 4, "a refused push changes nothing");
}

#[test]
fn a_tcp_endpoint_file_routes_control_over_tcp() {
    use std::io::{BufReader, Write as _};
    let d = tempfile::tempdir().unwrap();
    let ep = d.path().join("v.sock");
    // Nothing there yet, or a Unix socket: no endpoint.
    assert_eq!(tcp_endpoint(&ep).unwrap(), None);
    let uds = d.path().join("u.sock");
    let _l = UnixListener::bind(&uds).unwrap();
    assert_eq!(tcp_endpoint(&uds).unwrap(), None);
    // A guest's TCP listener: one line back for one line in.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        (&s).write_all(format!("echo {line}").as_bytes()).unwrap();
    });
    write_tcp_endpoint(&ep, addr).unwrap();
    assert_eq!(std::fs::read_to_string(&ep).unwrap(), format!("tcp {addr}\n"));
    assert_eq!(tcp_endpoint(&ep).unwrap(), Some(addr));
    let mut s = connect(&ep, CONTROL_PORT, Duration::from_secs(5)).unwrap();
    s.write_all(b"hi\n").unwrap();
    let mut back = String::new();
    BufReader::new(&s).read_line(&mut back).unwrap();
    assert_eq!(back, "echo hi\n");
    // STEP has no listener there: refused at once, not after the timeout.
    let t = Instant::now();
    let e = connect(&ep, 53, Duration::from_secs(30)).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
    assert!(e.to_string().contains("only the control port 52, not 53"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(5));
    // A file that names no endpoint is an error, retried until the timeout.
    std::fs::write(&ep, "garbage\n").unwrap();
    assert_eq!(tcp_endpoint(&ep).unwrap_err().kind(), io::ErrorKind::InvalidData);
    let e = connect(&ep, CONTROL_PORT, Duration::from_millis(30)).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::Timeout);
    assert!(e.to_string().contains("is no endpoint"), "{e}");
    // An unreadable path (a file as a directory) is an error too.
    assert!(tcp_endpoint(&ep.join("x")).is_err());
}

#[test]
fn a_trickling_guest_times_out_at_the_one_deadline() {
    // A guest that sends one byte every 20 ms, never a newline: each read succeeds well within
    // any per-read timeout, so only an overall deadline ends the call.
    let (a, mut b) = UnixStream::pair().unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = stop.clone();
    let t = std::thread::spawn(move || {
        while !s2.load(Ordering::Relaxed) {
            if b.write_all(b"x").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let mut c = Control::on(a).unwrap();
    let t0 = Instant::now();
    let e = c
        .call::<serde_json::Value>(Op::Health, Duration::from_millis(200))
        .unwrap_err();
    let took = t0.elapsed();
    stop.store(true, Ordering::Relaxed);
    t.join().unwrap();
    assert_eq!(e.code(), propel_proto::ErrorCode::Timeout, "{e}");
    assert!(e.to_string().contains("reply to `health`"), "{e}");
    assert!(took < Duration::from_millis(800), "{took:?}");
}

#[test]
fn a_guest_flooding_stale_frames_fails_the_call() {
    let (a, b) = UnixStream::pair().unwrap();
    let t = std::thread::spawn(move || {
        let mut b = b;
        // Replies to ids the host never sent, forever (until the host hangs up).
        for i in 1_000u64.. {
            let f = format!("{{\"id\":{i},\"ok\":true,\"result\":{{}}}}\n");
            if b.write_all(f.as_bytes()).is_err() {
                return;
            }
        }
    });
    let mut c = Control::on(a).unwrap();
    let t0 = Instant::now();
    let e = c
        .call::<serde_json::Value>(Op::Health, Duration::from_secs(30))
        .unwrap_err();
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(e.to_string().contains("frames that don't answer `health`"), "{e}");
    drop(c);
    t.join().unwrap();
}

fn go_on() -> Result<()> {
    Ok(())
}

#[test]
fn a_cancelled_call_says_nothing_to_the_vm_that_listens_now() {
    let vm = fake_vm(0, 0, false);
    let asked = propel_guest_init::testkit::renew_agent(&vm.guest.paths.renew_socket, |_| {
        "ok generators=7 threads=3 server=renewed\n".into()
    });
    let over = || Err(PropelError::Internal("the restore is over".into()));
    let e = renew_random(&vm.uds, Duration::from_secs(5), over).unwrap_err();
    assert!(e.to_string().contains("the restore is over"), "{e}");
    let inst = propel_proto::mds::MdsInstance {
        id: "ins_a".into(),
        name: None,
        snapshot: "snp_a".into(),
        snapshot_name: None,
        slot: None,
        created_at: "2026-12-12T00:00:00Z".into(),
    };
    let e = mds_set(
        &vm.uds,
        1,
        inst,
        serde_json::json!({}),
        Duration::from_secs(5),
        over,
    )
    .unwrap_err();
    assert!(e.to_string().contains("the restore is over"), "{e}");
    assert!(asked.lock().unwrap().is_empty());
    assert_eq!(vm.mds.snapshot().version, 0);

    // Nor does it wait for one.
    let t = Instant::now();
    let nobody = vm.dir.path().join("nobody.sock");
    renew_random(&nobody, Duration::from_secs(30), over).unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[test]
fn renew_random_reaches_the_agent_in_the_guests_jvm() {
    let vm = fake_vm(0, 0, false);
    let e = renew_random(&vm.uds, Duration::from_secs(5), go_on).unwrap_err();
    assert!(e.to_string().contains("connect "), "no agent: {e}");
    propel_guest_init::testkit::renew_agent(&vm.guest.paths.renew_socket, |_| {
        "ok generators=7 threads=3 server=renewed\n".into()
    });
    let r = renew_random(&vm.uds, Duration::from_secs(5), go_on).unwrap();
    assert_eq!((r.generators, r.threads, r.server.as_str()), (7, 3, "renewed"));

    let d = tempfile::tempdir().unwrap();
    let uds = wedged_after_hello(&vm.uds, d.path());
    with_a_timeout(|timeout| {
        let e = renew_random(&uds, timeout, go_on).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::Timeout, "{e}");
        match e.to_string() {
            e if e.contains("renew_random") => Ok(()),
            e => Err(e),
        }
    });
}

#[test]
fn mds_set_against_a_wedged_guest_ends_at_its_deadline() {
    let vm = fake_vm(0, 0, false);
    let d = tempfile::tempdir().unwrap();
    let uds = wedged_after_hello(&vm.uds, d.path());
    let inst = propel_proto::mds::MdsInstance {
        id: "ins_a".into(),
        name: None,
        snapshot: "snp_a".into(),
        snapshot_name: None,
        slot: None,
        created_at: "2026-12-12T00:00:00Z".into(),
    };
    with_a_timeout(|timeout| {
        let t0 = Instant::now();
        let e = mds_set(&uds, 1, inst.clone(), serde_json::json!({}), timeout, go_on).unwrap_err();
        let took = t0.elapsed();
        assert_eq!(e.code(), propel_proto::ErrorCode::Timeout, "{e}");
        match e.to_string().contains("mds_set") && took < timeout * 3 {
            true => Ok(()),
            false => Err(format!("{took:?} of {timeout:?}: {e}")),
        }
    });
}
