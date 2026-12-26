//! Every daemon-backed command against the fake daemon (the real listeners in front of
//! `FakeBackend`): its exact `--json` output, its human output and its exit codes.

use crate::testkit::{Daemon, json, run_ctx};
use propel_core::daemon::fake::{self, SNAPSHOT_ID};
use propel_proto::ErrorCode;
use propel_proto::api::{CreateInstanceRequest, Instance, InstanceState, PruneResponse, WaitMode};
use propel_proto::error::ErrorObject;
use serde_json::{Value, json};

const I1: &str = "ins_01JQ8000000000000000000001";
const I2: &str = "ins_01JQ8000000000000000000002";
const I3: &str = "ins_01JQ8000000000000000000003";

fn instance(n: u32, name: Option<&str>) -> Value {
    serde_json::to_value(fake::instance(n, name.map(str::to_owned), SNAPSHOT_ID)).unwrap()
}

#[test]
fn ls_warns_a_person_while_the_machine_is_nearly_out_of_memory() {
    let d = with_instances(1);
    assert!(!d.run(&["ls"]).out.contains("warning"));
    d.fake.state().memory_short = true;
    let r = d.run(&["ls"]);
    let last = r.out.lines().last().unwrap();
    assert!(
        last.starts_with("warning: this machine is nearly out of memory (8192 MiB available)"),
        "{last}"
    );
    assert!(last.contains("stop a server"), "{last}");
    // What a program reads stays what it was: it has `health`.
    assert_eq!(d.run(&["-q", "ls"]).out, format!("{I1}\n"));
    assert_eq!(d.run(&["--json", "ls"]).json().as_array().unwrap().len(), 1);
}

/// The uptime `ls` shows for the fake's instances (created 2026-12-09).
fn uptime() -> String {
    crate::ui::since("2026-12-09T00:00:00Z", jiff::Timestamp::now())
}

/// A daemon with `n` instances already running (ids `I1`…, names `lp-demo-1`…).
fn with_instances(n: u32) -> Daemon {
    let d = Daemon::start();
    for _ in 0..n {
        assert_eq!(d.run(&["-q", "spawn", "lp-demo"]).code, 0);
    }
    d
}

// ---- spawn ---------------------------------------------------------------------------------

#[test]
fn spawn_prints_the_daemons_instance() {
    let d = Daemon::start();
    let r = d.run(&["--json", "spawn", "lp-demo"]);
    assert_eq!(r.code, 0, "{}", r.err);
    // The wire shape, spelled out once. The CLI asks for an auto-generated name.
    assert_eq!(
        r.json(),
        json!({
            "id": I1,
            "name": "lp-demo-1",
            "backend": "firecracker",
            "snapshot": SNAPSHOT_ID,
            "snapshot_name": "lp-demo",
            "state": "ready",
            "slot": 0,
            "memory_backing": "hugetlb-2m",
            "ports": [{"guest": 25565, "proto": "tcp", "role": "game", "host": "127.0.0.1:25600", "direct": "10.201.0.2:25565"}],
            "timings_ms": {"load": 8.0, "step": 11.0, "renew": 4.0, "api_to_ready": 80.0, "load_to_slp": 60.0},
            "pid": 1001,
            "created_at": "2026-12-09T00:00:00Z",
            "log_offset": 0
        })
    );
    assert_eq!(r.err, "");
    assert_eq!(
        d.fake.state().last_spawn.clone().unwrap(),
        CreateInstanceRequest {
            auto_name: true,
            ..CreateInstanceRequest::new("lp-demo")
        },
        "the defaults are the API's, plus an auto name"
    );

    let r = d.run(&["spawn", "lp-demo", "--name", "lobby"]);
    assert_eq!(r.code, 0, "{}", r.err);
    // Another instance runs, so the hints name this one.
    assert_eq!(
        r.out,
        "✓ lobby   127.0.0.1:25620   80 ms\n  \
         logs: propel-engine logs -f lobby   reset: propel-engine reset lobby   stop: propel-engine kill lobby\n"
    );
    assert!(
        !d.fake.state().last_spawn.clone().unwrap().auto_name,
        "a name is a name"
    );
    let r = d.run(&["-q", "spawn", "lp-demo"]);
    assert_eq!(r.out, format!("{I3}\n"));
    let r = d.run(&["-v", "spawn", "lp-demo"]);
    assert!(
        r.out.contains(
            "\n  ins_01JQ8000000000000000000004 · hugetlb-2m · slot 3 · load→SLP 60.0 ms · load 8.0 ms · step 11.0 ms · api→ready 80.0 ms\n"
        ),
        "{}",
        r.out
    );
    assert!(
        r.out.starts_with("✓ lp-demo-3   127.0.0.1:25660   80 ms\n"),
        "{}",
        r.out
    );
}

#[test]
fn the_only_instance_needs_no_name_in_the_next_commands() {
    let d = Daemon::start();
    let r = d.run(&["spawn", "lp-demo"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        "✓ lp-demo-1   127.0.0.1:25600   80 ms\n  \
         logs: propel-engine logs -f   reset: propel-engine reset   stop: propel-engine kill\n"
    );
    assert_eq!(r.err, "", "a fast spawn shows no spinner off a terminal");
    // Freed numbers are reused, and a reset keeps the name.
    assert_eq!(d.run(&["-q", "spawn", "lp-demo", "--count", "2"]).code, 0);
    assert_eq!(d.run(&["kill", "lp-demo-1"]).code, 0);
    let r = d.run(&["--json", "spawn", "lp-demo"]);
    assert_eq!(r.json()["name"], "lp-demo-1");
    let r = d.run(&["--json", "reset", "lp-demo-1"]);
    assert_eq!(r.json()["name"], "lp-demo-1");
    // In colour: a green mark and time, a bold name, the address in the accent.
    let r = d.run_term(&["spawn", "lp-demo"], crate::testkit::COLOR);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with(
            "\x1b[1;32m✓\x1b[0m \x1b[1;97mlp-demo-4\x1b[0m   \x1b[38;5;105m127.0.0.1:25700\x1b[0m   \x1b[1;32m80 ms\x1b[0m\n"
        ),
        "{:?}",
        r.out
    );
}

#[test]
fn a_spawn_says_once_that_it_started_an_older_snapshot() {
    let mut two = [1, 2].map(|n| propel_core::daemon::fake::instance(n, Some(format!("w-{n}")), "snp"));
    let lines = |v: &[Instance]| crate::instances::spawned_lines(v, crate::ui::Style::PLAIN, false, None);
    assert_eq!(lines(&two).len(), 2);
    for i in &mut two {
        i.older_snapshot_reason = Some("the newest w lost its memory".into());
    }
    let l = lines(&two);
    assert_eq!(l.len(), 3, "{l:?}");
    assert_eq!(
        l[1],
        "  started from an older snapshot: the newest w lost its memory"
    );
}

#[test]
fn a_spawned_instance_lists_its_extra_ports_and_a_bad_name_never_reaches_the_daemon() {
    let mut i: propel_proto::api::Instance = serde_json::from_value(instance(1, None)).unwrap();
    i.ports.push(propel_proto::api::InstancePort {
        guest: 8123,
        proto: propel_proto::api::PortProto::Tcp,
        role: None,
        host: Some("127.0.0.1:25601".into()),
        direct: Some("10.201.0.2:8123".into()),
    });
    let mut extra = i.ports[1].clone();
    extra.guest = 9000;
    extra.host = None;
    i.ports.push(extra);
    let lines = crate::instances::spawned_lines(&[i], crate::ui::Style::PLAIN, false, None);
    assert!(
        lines.contains(&"  port 8123 → 127.0.0.1:25601".to_owned()),
        "{lines:?}"
    );
    assert!(lines.contains(&"  port 9000 → –".to_owned()), "{lines:?}");
    // A zero-kick reset says how many players it kept, and (verbose) how long the drain took.
    let mut r: propel_proto::api::Instance = serde_json::from_value(instance(2, Some("a"))).unwrap();
    for (n, want) in [(None, ""), (Some(0), ""), (Some(1), " · 1 player transferred")] {
        r.transferred = n;
        let lines = crate::instances::spawned_lines(
            &[r.clone()],
            crate::ui::Style::PLAIN,
            false,
            Some("rolled back"),
        );
        assert!(lines[0].ends_with(&format!("rolled back{want}")), "{lines:?}");
    }
    r.transferred = Some(2);
    r.timings_ms.drain = Some(61.4);
    let lines = crate::instances::spawned_lines(&[r], crate::ui::Style::PLAIN, true, Some("rolled back"));
    assert!(
        lines[0].ends_with("rolled back · 2 players transferred"),
        "{lines:?}"
    );
    assert!(lines[1].ends_with(" · drain 61 ms"), "{lines:?}");
    // And how many it cut off, and why.
    let mut r: propel_proto::api::Instance = serde_json::from_value(instance(2, Some("a"))).unwrap();
    r.cut_off = Some(propel_proto::api::CutOff {
        players: 2,
        why: "this server software has no `transfer` command".into(),
    });
    let lines = crate::instances::spawned_lines(&[r], crate::ui::Style::PLAIN, false, Some("rolled back"));
    let want = "  2 players cut off: this server software has no `transfer` command";
    assert_eq!(lines[1], want, "{lines:?}");

    let d = Daemon::start();
    let r = d.run(&["--json", "spawn", "lp-demo", "--name", "no spaces"]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    assert!(d.calls().is_empty(), "{:?}", d.calls());
}

/// No offset from the host's time with it, and no volume.
#[test]
fn a_spawn_goes_on_from_the_snapshots_time() {
    let d = Daemon::start();
    let r = d.run(&["--json", "spawn", "lp-demo", "--clock-from", "snapshot"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["clock"]["from"], "snapshot");
    let sent = d.fake.state().last_spawn.clone().unwrap();
    assert_eq!(sent.clock_from, propel_proto::api::ClockFrom::Snapshot);
    let r = d.run(&["spawn", "lp-demo", "--clock-from", "snapshot"]);
    assert!(
        r.out.contains("clock from the snapshot's time, 1h behind"),
        "{}",
        r.out
    );
    let both = [
        "spawn",
        "lp-demo",
        "--clock-from",
        "snapshot",
        "--clock-offset",
        "1h",
    ];
    let r = d.run(&both);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(r.err.contains("doesn't go with clock_offset_ms"), "{}", r.err);
    let r = d.run(&["spawn", "lp-demo", "--clock-from", "snapshot", "--volume", "v"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(r.err.contains("doesn't go with a volume"), "{}", r.err);
}

#[test]
fn spawn_maps_every_flag_and_count_gives_an_array() {
    let d = Daemon::start();
    let r = d.run(&[
        "--json",
        "spawn",
        "lp-demo",
        "--name",
        "w",
        "--count",
        "2",
        "--clock-offset",
        "+1d",
        "--wait",
        "none",
        "--timeout",
        "10s",
        "--wait-capacity",
        "5s",
        "--rebuild-stale",
        "--replace",
        "--no-inject-entropy",
        "--owner",
        "ci",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let want = CreateInstanceRequest {
        name: Some("w".into()),
        count: 2,
        clock_offset_ms: 86_400_000,
        wait: WaitMode::None,
        timeout_ms: 10_000,
        wait_capacity_ms: 5_000,
        rebuild_stale: true,
        replace: true,
        inject_entropy: false,
        owner: Some("ci".into()),
        ..CreateInstanceRequest::new("lp-demo")
    };
    assert_eq!(d.fake.state().last_spawn.clone().unwrap(), want);
    let v = r.json();
    let names: Vec<&str> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["w-1", "w-2"]);
    assert_eq!(v[0]["state"], "starting");
    assert_eq!(v[0]["clock"]["offset_ms"], 86_400_000);

    // Humans: one row each, then one hint.
    let r = d.run(&[
        "spawn",
        "lp-demo",
        "--count",
        "2",
        "--wait",
        "none",
        "--clock-offset",
        "-1h",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(
        lines,
        [
            "✓ lp-demo-1   127.0.0.1:25640   starting",
            "  clock -3600000 ms (1 step, +0 ms from target)",
            "✓ lp-demo-2   127.0.0.1:25660   starting",
            "  clock -3600000 ms (1 step, +0 ms from target)",
            "  list: propel-engine ls   stop: propel-engine kill --snapshot lp-demo",
        ]
    );
}

#[test]
fn spawn_failures_keep_the_daemons_code() {
    let d = with_instances(3);
    // 4 fit; a fifth doesn't: exit 7, and the others stay.
    let r = d.run(&["--json", "spawn", "lp-demo", "--count", "2"]);
    assert_eq!(r.code, 7, "{}", r.err);
    assert_eq!(r.out, "");
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::CapacityExhausted);
    assert!(e.retryable);
    let r = d.run(&["spawn", "lp-demo", "--count", "2"]);
    assert_eq!(r.code, 7);
    assert!(r.err.starts_with("error[capacity_exhausted]: "), "{}", r.err);
    assert_eq!(r.err.lines().count(), 1, "one line: {}", r.err);
    assert_eq!(d.fake.state().instances.len(), 3);

    let r = d.run(&["spawn", "lp-demo", "--name", "a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let r = d.run(&["--json", "spawn", "lp-demo", "--name", "a"]);
    assert_eq!(r.code, ErrorCode::NameConflict.exit_code());
    assert_eq!(r.error().error.code, ErrorCode::NameConflict);
    let r = d.run(&["--json", "spawn", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    // A bad name never reaches the daemon.
    let before = d.calls().len();
    assert_eq!(d.run(&["spawn", "lp-demo", "--name", "Bad Name"]).code, 2);
    assert_eq!(d.calls().len(), before);
}

#[test]
fn spawn_defaults_to_the_recipes_snapshot_then_the_only_one() {
    use crate::instances::default_snapshot;
    let t = tempfile::tempdir().unwrap();
    // No recipe: the daemon is asked.
    assert_eq!(default_snapshot(t.path()).unwrap(), None);
    // A recipe without a name: the name its directory gives (what `build` names it).
    let dir = t.path().join("My Server");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("propel.toml"),
        "[server]\ntype = \"paper@26.3\"\neula = true\n",
    )
    .unwrap();
    assert_eq!(default_snapshot(&dir).unwrap().as_deref(), Some("my-server"));
    let bad = t.path().join("___");
    std::fs::create_dir(&bad).unwrap();
    std::fs::write(
        bad.join("propel.toml"),
        "[server]\ntype = \"paper@26.3\"\neula = true\n",
    )
    .unwrap();
    let e = default_snapshot(&bad).unwrap_err();
    assert!(e.to_string().contains("has no `name`"), "{e}");
    std::fs::write(
        dir.join("propel.toml"),
        "name = \"lp-demo\"\n[server]\ntype = \"paper@26.3\"\neula = true\n",
    )
    .unwrap();
    assert_eq!(default_snapshot(&dir).unwrap().as_deref(), Some("lp-demo"));
    // A `[dev]` table changes nothing, not even with a `name` in it.
    std::fs::write(
        dir.join("propel.toml"),
        "name = \"lp-demo\"\n[server]\ntype = \"paper@26.3\"\neula = true\n[dev]\nname = \"x\"\n",
    )
    .unwrap();
    assert_eq!(default_snapshot(&dir).unwrap().as_deref(), Some("lp-demo"));
    std::fs::write(dir.join("propel.toml"), "bogus").unwrap();
    assert_eq!(
        default_snapshot(&dir).unwrap_err().code(),
        ErrorCode::RecipeInvalid
    );
    // A recipe that isn't a file is an I/O error, not "no recipe".
    std::fs::remove_file(dir.join("propel.toml")).unwrap();
    std::fs::create_dir(dir.join("propel.toml")).unwrap();
    assert_eq!(default_snapshot(&dir).unwrap_err().code(), ErrorCode::Internal);

    // The tests run where there is no propel.toml: `spawn` takes the daemon's only snapshot.
    assert!(!std::path::Path::new("propel.toml").exists());
    let d = Daemon::start();
    let r = d.run(&["--json", "spawn"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["snapshot"], SNAPSHOT_ID);
    assert_eq!(d.fake.state().last_spawn.clone().unwrap().snapshot, "lp-demo");
    // Several to choose from: their names and the hint.
    let mut other = fake::snapshot();
    other
        .manifest
        .insert("id".into(), json!("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4Y"));
    other.manifest.insert("name".into(), json!("skyblock"));
    let mut same_name = fake::snapshot();
    same_name
        .manifest
        .insert("id".into(), json!("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4V"));
    let mut stale = fake::snapshot();
    stale.manifest.insert("name".into(), json!("stale-one"));
    stale.eligible = false;
    d.fake.state().snapshots.extend([other, same_name, stale]);
    let r = d.run(&["spawn"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(
        r.err,
        "error[invalid_argument]: 2 snapshots could be spawned: lp-demo, skyblock\nhint:  propel-engine spawn <name>\n"
    );
    let r = d.run(&["--json", "spawn"]);
    assert_eq!(
        r.error().error.details.unwrap()["hint"],
        "propel-engine spawn <name>"
    );
    // None at all.
    d.fake.state().snapshots.clear();
    let r = d.run(&["spawn"]);
    assert_eq!(r.code, 5, "{}", r.err);
    assert!(
        r.err
            .ends_with("\nhint:  propel-engine init && propel-engine build\n"),
        "{}",
        r.err
    );
}

// ---- ls ------------------------------------------------------------------------------------

#[test]
fn ls_lists_the_daemons_instances() {
    let d = Daemon::start();
    let r = d.run(&["ls"]);
    assert_eq!(
        (r.code, r.out.as_str()),
        (0, "No instances. propel-engine spawn restores one.\n")
    );
    assert_eq!(d.run(&["--json", "ls"]).json(), json!([]));

    d.run(&["spawn", "lp-demo", "--name", "a"]);
    d.run(&["spawn", "lp-demo"]);
    let mut crashed = fake::instance(9, None, "snp_other");
    crashed.state = InstanceState::Crashed;
    d.fake.state().exited.push(crashed.clone());

    let r = d.run(&["--json", "ls"]);
    assert_eq!(
        r.json(),
        json!([instance(1, Some("a")), instance(2, Some("lp-demo-1"))])
    );
    let r = d.run(&["ls"]);
    let up = uptime();
    assert_eq!(
        r.out,
        format!(
            "NAME       STATE  ADDRESS          SNAPSHOT  UPTIME\n\
             a          ready  127.0.0.1:25600  lp-demo   {up}\n\
             lp-demo-1  ready  127.0.0.1:25620  lp-demo   {up}\n"
        )
    );
    assert!(r.out.lines().all(|l| l.chars().count() <= 80));
    // -v: the ids, the backing and the snapshot's id.
    let r = d.run(&["-v", "ls"]);
    let head = r.out.lines().next().unwrap();
    assert!(head.starts_with("ID ") && head.contains(" BACKING "), "{}", r.out);
    assert!(r.out.contains(&format!("{I1}  a ")), "{}", r.out);
    assert!(
        r.out.contains(" hugetlb-2m ") && r.out.contains(SNAPSHOT_ID),
        "{}",
        r.out
    );
    // An unnamed instance (an API spawn) is its id; one of an unnamed snapshot shows its short
    // id; an exited one has no uptime.
    let mut api = fake::instance(7, None, "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4Z");
    api.state = InstanceState::Failed;
    let lines = crate::instances::ls_lines(&[api], crate::ui::Style::PLAIN, false, jiff::Timestamp::now());
    assert_eq!(
        lines[1],
        "ins_01JQ8000000000000000000007  failed  127.0.0.1:25720  snp_01JF7Q3XKZ8T  –"
    );
    // A starting one is yellow; nothing spawned has no hint.
    let mut starting = fake::instance(8, Some("s".into()), SNAPSHOT_ID);
    starting.state = InstanceState::Starting;
    let style = crate::ui::Style { color: true };
    let lines = crate::instances::ls_lines(&[starting], style, false, jiff::Timestamp::now());
    assert!(lines[1].contains("\x1b[33mstarting\x1b[0m"), "{lines:?}");
    assert_eq!(crate::instances::hint(&[], true, style), None);
    // A volume-backed one hibernates; `reset` would refuse it.
    let mut durable = fake::instance(9, Some("w".into()), SNAPSHOT_ID);
    durable.volume = Some("vol_1".into());
    let plain = crate::ui::Style::PLAIN;
    let h = crate::instances::hint(std::slice::from_ref(&durable), true, plain).unwrap();
    assert!(
        !h.contains("reset") && h.contains("propel-engine hibernate "),
        "{h}"
    );
    let h = crate::instances::hint(&[durable], false, plain).unwrap();
    assert!(
        h.contains("propel-engine hibernate w ") && h.contains("propel-engine kill w"),
        "{h}"
    );

    // --all adds the exited ones; --snapshot filters by every snapshot a name or prefix means.
    let r = d.run(&["--json", "ls", "--all"]);
    assert_eq!(r.json().as_array().unwrap().len(), 3);
    assert_eq!(r.json()[2], serde_json::to_value(&crashed).unwrap());
    for s in ["lp-demo", SNAPSHOT_ID, &SNAPSHOT_ID[..12]] {
        let r = d.run(&["--json", "ls", "--all", "--snapshot", s]);
        assert_eq!(r.code, 0, "{s}: {}", r.err);
        assert_eq!(r.json().as_array().unwrap().len(), 2, "{s}");
    }
    let r = d.run(&["--json", "ls", "--snapshot", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
}

// ---- reset ---------------------------------------------------------------------------------

#[test]
fn reset_restores_in_the_same_slot() {
    let d = Daemon::start();
    let r = d.run(&["--json", "reset"]);
    assert_eq!(r.code, 5, "no instance: {}", r.err);
    assert_eq!(r.error().error.details.unwrap()["hint"], "propel-engine spawn");
    let r = d.run(&["reset"]);
    assert_eq!(
        r.err,
        "error[not_found]: no running instance\nhint:  propel-engine spawn\n"
    );

    d.run(&["spawn", "lp-demo", "--name", "a"]);
    let r = d.run(&["--json", "reset", "--timeout", "5s"]);
    assert_eq!(r.code, 0, "the only one: {}", r.err);
    let mut want = instance(2, Some("a"));
    want["slot"] = json!(0);
    want["ports"] = instance(1, None)["ports"].clone();
    assert_eq!(r.json(), want);
    assert!(
        d.calls().contains(&"reset a timeout_ms=5000".to_owned()),
        "{:?}",
        d.calls()
    );

    let r = d.run(&["reset", "a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "⟳ a   127.0.0.1:25600   80 ms   rolled back\n");
    let r = d.run(&["-v", "reset", "a"]);
    assert!(r.out.contains(" · hugetlb-2m · slot 0 · "), "{}", r.out);
    let r = d.run(&["-q", "reset", "a"]);
    assert_eq!(r.out.lines().count(), 1);
    let r = d.run_term(&["reset", "a"], crate::testkit::COLOR);
    assert!(r.out.starts_with("\x1b[38;5;105m⟳\x1b[0m "), "{:?}", r.out);
    assert!(r.out.ends_with("\x1b[2mrolled back\x1b[0m\n"), "{:?}", r.out);

    // Into another snapshot; one that isn't there changes nothing.
    let mut other = d.fake.state().snapshots[0].clone();
    other.manifest["id"] = json!("snp_01JQ7Z0000000000000000000B");
    other.manifest["name"] = json!("other");
    d.fake.state().snapshots.push(other);
    let r = d.run(&["--json", "reset", "a", "--snapshot", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    let r = d.run(&["reset", "a", "--snapshot", "other"]);
    assert_eq!(r.out, "⟳ a   127.0.0.1:25600   80 ms   now other\n", "{}", r.err);
    let r = d.run(&["--json", "reset", "a"]);
    assert_eq!(r.json()["snapshot_name"], "other", "its own from now on");
    let last = d.calls().into_iter().rfind(|c| c.contains("snapshot="));
    assert_eq!(last.unwrap(), "reset a timeout_ms=30000 snapshot=other");
    let args = ["reset", "a", "--snapshot", "other", "--wait-capacity", "0s"];
    assert_eq!(d.run(&args).code, 0);
    let last = d.calls().into_iter().rfind(|c| c.starts_with("reset "));
    assert_eq!(
        last.unwrap(),
        "reset a timeout_ms=30000 snapshot=other wait_capacity_ms=0"
    );

    d.run(&["spawn", "lp-demo"]);
    let r = d.run(&["--json", "reset"]);
    assert_eq!(r.code, 2, "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.message, "2 instances are running: a, lp-demo-1; name one");
    assert_eq!(e.details.unwrap()["instances"], json!(["a", "lp-demo-1"]));
    let r = d.run(&["reset"]);
    assert!(
        r.err.ends_with("\nhint:  propel-engine reset <name>\n"),
        "{}",
        r.err
    );
    let r = d.run(&["--json", "reset", "nope"]);
    assert_eq!(r.code, 5);
}

// ---- exec ----------------------------------------------------------------------------------

#[test]
fn exec_runs_console_lines_and_shell_commands() {
    let d = with_instances(1);
    let r = d.run(&[
        "--json",
        "exec",
        I1,
        "list",
        "--expect",
        "ran",
        "--idle",
        "100ms",
        "--timeout",
        "2s",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json(),
        json!({"matched": true, "lines": ["[00:00:04 INFO]: ran list"], "offset_from": 100, "offset_to": 140})
    );
    assert!(
        d.calls().iter().any(|c| c
            .contains(r#"Console { line: "list", expect: Some("ran"), idle_ms: 100, timeout_ms: 2000 }"#)),
        "{:?}",
        d.calls()
    );
    let r = d.run(&["exec", I1, "list"]);
    assert_eq!(r.out, "[00:00:04 INFO]: ran list\n");
    let r = d.run(&["--json", "exec", I1, "list", "--expect", "nothing like it"]);
    assert_eq!((r.code, r.error().error.code), (4, ErrorCode::ExpectNotMatched));

    let r = d.run(&["--json", "exec", I1, "--shell", "--", "uname", "-r"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json(),
        json!({"status": 0, "stdout": "uname -r\n", "stderr": ""})
    );
    let r = d.run(&["exec", I1, "--shell", "--", "uname", "-r"]);
    assert_eq!((r.code, r.out.as_str()), (0, "uname -r\n"));
    let r = d.run(&["exec", I1, "--shell", "--", "false", "x"]);
    // The child's status is the command's, with no error line of Propel's own.
    assert_eq!(r.code, 1);
    assert_eq!((r.out.as_str(), r.err.as_str()), ("false x\n", ""));
    let r = d.run(&["--json", "exec", "nope", "list"]);
    assert_eq!(r.code, 5);
}

#[test]
fn exec_takes_the_only_instance_in_all_four_forms() {
    let d = with_instances(1);
    // `exec LINE`: the only running instance.
    let r = d.run(&["exec", "say hi"]);
    assert_eq!(
        (r.code, r.out.as_str()),
        (0, "[00:00:04 INFO]: ran say hi\n"),
        "{}",
        r.err
    );
    assert!(
        d.calls().iter().any(|c| c.starts_with("exec lp-demo-1 Console")),
        "{:?}",
        d.calls()
    );
    // `exec INSTANCE LINE`.
    let r = d.run(&["exec", "lp-demo-1", "list"]);
    assert_eq!(r.code, 0, "{}", r.err);
    // `exec --shell -- ARGV` and `exec INSTANCE --shell -- ARGV`.
    let r = d.run(&["exec", "--shell", "--", "uname", "-r"]);
    assert_eq!((r.code, r.out.as_str()), (0, "uname -r\n"), "{}", r.err);
    let r = d.run(&["exec", "lp-demo-1", "--shell", "--", "id"]);
    assert_eq!((r.code, r.out.as_str()), (0, "id\n"), "{}", r.err);
    // Two running: the bare forms name them.
    d.run(&["-q", "spawn", "lp-demo"]);
    let r = d.run(&["exec", "list"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert!(r.err.contains("lp-demo-1, lp-demo-2"), "{}", r.err);
    assert!(
        r.err.ends_with("hint:  propel-engine exec <name> LINE\n"),
        "{}",
        r.err
    );
    let r = d.run(&["exec", "--shell", "--", "id"]);
    assert!(
        r.err
            .ends_with("hint:  propel-engine exec <name> --shell -- ARGV…\n"),
        "{}",
        r.err
    );
    // Bad shapes never reach the daemon.
    let before = d.calls().len();
    let r = d.run(&["--json", "exec"]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    assert!(
        r.error().error.message.contains("console line is required"),
        "{}",
        r.err
    );
    let r = d.run(&["exec", "a", "b", "--shell", "--", "id"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(d.calls().len(), before);
}

#[test]
fn exec_words_parse_into_instance_and_line() {
    use clap::Parser;
    let target = |argv: &[&str]| {
        let cli = crate::cli::Cli::try_parse_from(
            ["propel-engine", "exec"].into_iter().chain(argv.iter().copied()),
        );
        cli.map(|c| {
            let crate::cli::Cmd::Exec(a) = c.cmd else { panic!() };
            a.target()
                .map(|(i, l)| (i.map(str::to_owned), l.map(str::to_owned)))
        })
    };
    let s = |x: &str| Some(x.to_owned());
    assert_eq!(target(&["list"]).unwrap(), Ok((None, s("list"))));
    assert_eq!(target(&["srv-1", "list"]).unwrap(), Ok((s("srv-1"), s("list"))));
    assert_eq!(target(&["--shell", "--", "id"]).unwrap(), Ok((None, None)));
    assert_eq!(
        target(&["srv-1", "--shell", "--", "id", "-u"]).unwrap(),
        Ok((s("srv-1"), None))
    );
    assert!(
        target(&[])
            .unwrap()
            .unwrap_err()
            .contains("console line is required")
    );
    assert!(
        target(&["a", "b", "--shell", "--", "id"])
            .unwrap()
            .unwrap_err()
            .contains("--shell takes at most")
    );
    // clap itself refuses three words, --shell without ARGV, and ARGV without --shell.
    assert!(target(&["a", "b", "c"]).is_err());
    assert!(target(&["--shell"]).is_err());
    assert!(target(&["a", "--", "id"]).is_err());
    assert!(target(&["a", "--shell", "--expect", "x", "--", "id"]).is_err());
}

// ---- logs ----------------------------------------------------------------------------------

/// Takes `n` lines, then reports a closed pipe.
struct Head {
    lines: usize,
    out: Vec<u8>,
}

impl std::io::Write for Head {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.out.iter().filter(|&&c| c == b'\n').count() >= self.lines {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        self.out.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn logs_print_the_paper_log() {
    let d = with_instances(1);
    let r = d.run(&["logs", I1]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        "[00:00:01 INFO]: Done (1.0s)!\n[00:00:02 INFO]: joined\n[00:00:03 INFO]: left\n"
    );
    let r = d.run(&["--json", "logs", I1, "--from", "30"]);
    let v: Vec<Value> = r.out.lines().map(json).collect();
    assert_eq!(
        v,
        [
            json!({"offset": 30, "next": 54, "text": "[00:00:02 INFO]: joined"}),
            json!({"offset": 54, "next": 76, "text": "[00:00:03 INFO]: left"}),
        ]
    );
    assert!(
        d.calls()
            .contains(&format!("logs {I1} from=Some(30) follow=false"))
    );

    // A follow runs until its reader goes away (`| head -2`): then it ends quietly.
    let mut head = Head {
        lines: 2,
        out: Vec::new(),
    };
    let (code, err) = d.run_into(&["logs", "-f", I1], &mut head);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        String::from_utf8(head.out).unwrap(),
        "[00:00:01 INFO]: Done (1.0s)!\n[00:00:02 INFO]: joined\n"
    );
    assert!(d.calls().contains(&format!("logs {I1} from=None follow=true")));

    let r = d.run(&["--json", "logs", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    assert!(crate::instances::logs_path("x y", &logs_args(&[])).ends_with("/x%20y/logs"));
    // No instance argument: the only running one.
    let r = d.run(&["logs"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        d.calls()
            .contains(&"logs lp-demo-1 from=None follow=false".to_owned())
    );
    d.run(&["-q", "spawn", "lp-demo"]);
    let r = d.run(&["logs"]);
    assert_eq!(r.code, 2);
    assert!(r.err.ends_with("hint:  propel-engine logs <name>\n"), "{}", r.err);
}

#[test]
fn a_follow_ends_with_its_instance_and_fails_when_it_crashed() {
    let d = with_instances(1);
    let soon = || std::thread::sleep(std::time::Duration::from_millis(5));
    // Once the next follow has reached the daemon.
    let end = |state: InstanceState, error: Option<ErrorObject>| {
        let fake = d.fake.clone();
        let follows = move || {
            fake.state()
                .calls
                .iter()
                .filter(|c| c.starts_with("logs "))
                .count()
        };
        let (fake, before) = (d.fake.clone(), follows());
        std::thread::spawn(move || {
            let t = std::time::Instant::now();
            while follows() == before && t.elapsed().as_secs() < 30 {
                soon();
            }
            let mut s = fake.state();
            let mut i = s.instances.remove(0);
            i.state = state;
            i.error = error;
            s.exited.push(i);
        })
    };
    let t = end(
        InstanceState::Crashed,
        Some(ErrorObject::new(ErrorCode::GuestCrashed, "the JVM exited 137")),
    );
    let r = d.run(&["logs", "-f", I1]);
    t.join().unwrap();
    assert_eq!(r.code, ErrorCode::GuestCrashed.exit_code(), "{}", r.err);
    assert!(r.out.ends_with("[00:00:03 INFO]: left\n"), "{}", r.out);
    assert!(r.err.contains("the JVM exited 137"), "{}", r.err);

    // Crashed with no error recorded: still a failure, named.
    d.fake.state().exited.clear();
    d.run(&["-q", "spawn", "lp-demo"]);
    let id = d.fake.state().instances[0].id.clone();
    let t = end(InstanceState::Failed, None);
    let r = d.run(&["logs", "-f", &id]);
    t.join().unwrap();
    assert_eq!(r.code, ErrorCode::GuestCrashed.exit_code(), "{}", r.err);
    assert!(r.err.contains(" failed"), "{}", r.err);

    // Stopped (a kill): the follow just ends.
    d.fake.state().exited.clear();
    d.run(&["-q", "spawn", "lp-demo"]);
    let id = d.fake.state().instances[0].id.clone();
    let t = end(InstanceState::Stopped, None);
    let r = d.run(&["logs", "-f", &id]);
    t.join().unwrap();
    assert_eq!(r.code, 0, "{}", r.err);

    // The stream ended before the daemon listed the VM's death: waited for, then a failure.
    d.fake.state().exited.clear();
    d.run(&["-q", "spawn", "lp-demo"]);
    let id = d.fake.state().instances[0].id.clone();
    let t = end(InstanceState::Ready, None);
    let fake = d.fake.clone();
    let late = std::thread::spawn(move || {
        while fake.state().exited.is_empty() {
            soon();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        fake.state().exited[0].state = InstanceState::Crashed;
    });
    let r = d.run(&["logs", "-f", &id]);
    t.join().unwrap();
    late.join().unwrap();
    assert_eq!(r.code, ErrorCode::GuestCrashed.exit_code(), "{}", r.err);
    assert!(r.err.contains(" crashed"), "{}", r.err);

    // Its log ended and it stays `ready` (the server process exited, the VM runs on): a failure.
    d.fake.state().exited.clear();
    d.run(&["-q", "spawn", "lp-demo"]);
    let id = d.fake.state().instances[0].id.clone();
    let t = end(InstanceState::Ready, None);
    let r = d.run(&["logs", "-f", &id]);
    t.join().unwrap();
    assert_eq!(r.code, ErrorCode::GuestCrashed.exit_code(), "{}", r.err);
    assert!(r.err.contains("exited: its log ended"), "{}", r.err);
}

#[test]
fn a_server_in_small_pages_for_want_of_big_ones_says_so() {
    let plain = crate::ui::Style::PLAIN;
    let mut i = fake::instance(1, Some("a".into()), SNAPSHOT_ID);
    let lines = |i: &Instance| crate::instances::spawned_lines(std::slice::from_ref(i), plain, false, None);
    let usual = lines(&i);
    i.memory_backing_reason = Some("the host could make only 1776 of 2112 2 MiB pages".into());
    let told = lines(&i);
    assert_eq!(told[..usual.len()], usual[..]);
    assert_eq!(
        told[usual.len()..],
        ["  in 4 KiB pages, which is slower: the host could make only 1776 of 2112 2 MiB pages"]
    );
}

#[test]
fn a_spawn_that_rewarmed_its_snapshot_says_so() {
    let mut i = fake::instance(1, Some("a".into()), SNAPSHOT_ID);
    i.timings_ms.warm = Some(1830.0);
    let plain = crate::ui::Style::PLAIN;
    let lines = crate::instances::spawned_lines(std::slice::from_ref(&i), plain, false, None);
    assert!(lines[0].ends_with("memory warmed in 1830 ms"), "{lines:?}");
    // Verbose shows it among the timings instead.
    let lines = crate::instances::spawned_lines(&[i], plain, true, None);
    assert!(!lines[0].contains("warmed"), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains(" · warm 1830 ms")), "{lines:?}");

    // The spinner asks for the snapshot's hot tier first (an evicted one is re-warmed).
    let d = Daemon::start();
    let r = d.run(&["spawn", "lp-demo"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        d.calls().iter().any(|c| c.starts_with("get_snapshot")),
        "{:?}",
        d.calls()
    );
}

#[test]
fn ls_quiet_prints_one_id_per_line() {
    let d = with_instances(2);
    let r = d.run(&["-q", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let ids: Vec<String> = d.fake.state().instances.iter().map(|i| i.id.clone()).collect();
    assert_eq!(r.out, format!("{}\n{}\n", ids[0], ids[1]));
}

/// The real Paper 26.3 log of an offline server (see `logfilter`).
const OFFLINE: &str =
    include_str!("../../../propel-core/tests/golden/mc/paper-26.3-b273-offline-discovery.log");

#[test]
fn logs_hide_the_offline_discovery_noise_unless_raw_verbose_or_json() {
    let d = with_instances(1);
    d.fake.state().log = OFFLINE.lines().map(str::to_owned).collect();
    let all = OFFLINE.lines().count();
    let r = d.run(&["logs"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(!r.out.contains("UnknownHostException: discovery"), "{}", r.out);
    assert_eq!(r.out.lines().count(), all - 68);
    assert!(
        r.out.contains("UnknownHostException: fill.papermc.io"),
        "other noise stays"
    );
    for raw in [&["logs", "--raw"][..], &["-v", "logs"]] {
        let r = d.run(raw);
        assert_eq!(r.out.lines().count(), all, "{raw:?}");
    }
    let r = d.run(&["--json", "logs"]);
    assert_eq!(r.out.lines().count(), all);
    // A follow cut short by its reader ends quietly, filter and all.
    let mut head = Head {
        lines: 10,
        out: Vec::new(),
    };
    let (code, err) = d.run_into(&["logs", "-f"], &mut head);
    assert_eq!(code, 0, "{err}");
    // A `Failed to connect` at the very end of the stream is held, then printed.
    d.fake.state().log = vec![
        "[00:00:01 INFO]: a".into(),
        "[00:14:04 WARN]: Failed to connect".into(),
    ];
    let r = d.run(&["logs"]);
    assert_eq!(r.out, "[00:00:01 INFO]: a\n[00:14:04 WARN]: Failed to connect\n");
}

fn logs_args(argv: &[&str]) -> crate::cli::LogsArgs {
    use clap::Parser;
    let cli =
        crate::cli::Cli::try_parse_from(["propel-engine", "logs"].into_iter().chain(argv.iter().copied()))
            .unwrap();
    let crate::cli::Cmd::Logs(a) = cli.cmd else {
        panic!()
    };
    a
}

#[test]
fn a_write_error_other_than_a_closed_pipe_is_internal() {
    struct Broken;
    impl std::io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let e = crate::instances::write_or_stop(&mut Broken, "x").unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
}

// ---- ping ----------------------------------------------------------------------------------

#[test]
fn ping_reaches_an_instances_game_port() {
    let d = with_instances(1);
    let a = super::ping::paper(super::ping::REAL_STATUS);
    d.fake.state().instances[0].ports[0].host = Some(a.to_string());
    let r = d.run(&["--json", "ping", I1]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["version"], "Paper 26.3");
    // Through the TCP listener too (its address is loopback, so the instance's is kept).
    let a = super::ping::paper(super::ping::REAL_STATUS);
    d.fake.state().instances[0].ports[0].host = Some(a.to_string());
    let host = format!("http://{}", d.http);
    let r = d.run(&["--host", &host, "--json", "ping", I1]);
    assert_eq!(r.code, 0, "{}", r.err);

    let mut crashed = fake::instance(5, None, SNAPSHOT_ID);
    crashed.state = InstanceState::Crashed;
    d.fake.state().exited.push(crashed);
    let r = d.run(&["--json", "ping", "ins_01JQ8000000000000000000005"]);
    assert_eq!(r.code, 5, "{}", r.err);
    assert!(r.error().error.message.contains("(crashed)"), "{}", r.err);
    d.fake.state().instances[0].ports.clear();
    assert_eq!(d.run(&["--json", "ping", I1]).code, 5);
    d.fake.state().instances[0].ports = fake::instance(1, None, SNAPSHOT_ID).ports;
    d.fake.state().instances[0].ports[0].host = Some("not an address".into());
    assert_eq!(d.run(&["--json", "ping", I1]).code, 1);
}

#[test]
fn ping_without_a_target_pings_the_only_instance() {
    let d = with_instances(1);
    let a = super::ping::paper(super::ping::REAL_STATUS);
    d.fake.state().instances[0].ports[0].host = Some(a.to_string());
    let r = d.run(&["ping"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with(&format!("✓ {a}  Paper 26.3 (protocol ")),
        "{}",
        r.out
    );
    d.run(&["-q", "spawn", "lp-demo"]);
    let r = d.run(&["ping"]);
    assert_eq!(r.code, 2);
    assert!(r.err.ends_with("hint:  propel-engine ping <name>\n"), "{}", r.err);
}

#[test]
fn ping_through_a_remote_daemon_dials_that_host() {
    use crate::client::{Client, Target};
    let d = with_instances(1);
    let a = super::ping::paper(super::ping::REAL_STATUS);
    d.fake.state().instances[0].ports[0].host = Some(format!("127.0.0.1:{}", a.port()));
    let c = Client::new(&d.ctx(), Some(&crate::cli::Host::Http(d.http.to_string())));
    let Target::Tcp { .. } = &c.target else { panic!() };
    // `localhost:PORT` stands for the daemon's host here; it resolves to the same listener.
    let mut remote = c.clone();
    remote.target = Target::Tcp {
        addr: format!("localhost:{}", d.http.port()),
        token: Some(d.token.clone()),
    };
    let addrs = crate::instances::ping_target(&remote, I1).unwrap();
    assert!(
        addrs.iter().all(|x| x.port() == a.port() && x.ip().is_loopback()),
        "{addrs:?}"
    );
}

// ---- kill ----------------------------------------------------------------------------------

#[test]
fn kill_removes_instances_and_reports_each() {
    let d = with_instances(3);
    let r = d.run(&["--json", "kill", I1]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json(), json!([{"id": I1, "state": "gone"}]));
    let r = d.run(&["kill", I2]);
    assert_eq!(r.out, format!("✓ Stopped {I2}\n"));

    // Every target is tried; the first failure is the exit code, after what went.
    let r = d.run(&["kill", "lp-demo-3", "nope"]);
    assert_eq!(r.code, 5, "{}", r.err);
    assert_eq!(r.out, "✓ Stopped lp-demo-3\n");
    assert!(r.err.starts_with("error[not_found]: "), "{}", r.err);
    let r = d.run(&["--json", "kill", "nope"]);
    assert_eq!((r.code, r.out.as_str()), (5, ""));
    let r = d.run(&["kill", "nope", "--ignore-missing"]);
    assert_eq!((r.code, r.out.as_str()), (0, "No instances to kill.\n"));
    assert_eq!(d.run(&["-q", "kill", "--all"]).out, "");

    // --all takes the exited ones too; --snapshot every instance of a name.
    d.run(&["spawn", "lp-demo", "--count", "2"]);
    let mut other = fake::instance(8, None, "snp_other");
    other.state = InstanceState::Crashed;
    d.fake.state().exited.push(other);
    let r = d.run(&["--json", "kill", "--snapshot", "lp-demo"]);
    assert_eq!(r.json().as_array().unwrap().len(), 2, "{}", r.out);
    let r = d.run(&["--json", "kill", "--all"]);
    assert_eq!(
        r.json(),
        json!([{"id": "ins_01JQ8000000000000000000008", "state": "gone"}])
    );
    assert!(d.fake.state().exited.is_empty());
    let r = d.run(&["--json", "kill", "--snapshot", "nope"]);
    assert_eq!(r.code, 5);
}

#[test]
fn kill_without_arguments_stops_the_only_instance() {
    let d = Daemon::start();
    let r = d.run(&["kill"]);
    assert_eq!((r.code, r.out.as_str()), (0, "No running instances.\n"));
    assert_eq!(d.run(&["-q", "kill"]).out, "");
    assert_eq!(d.run(&["--json", "kill"]).json(), json!([]));
    d.run(&["-q", "spawn", "lp-demo", "--count", "2"]);
    let r = d.run(&["kill"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(
        r.err,
        "error[invalid_argument]: 2 instances are running: lp-demo-1, lp-demo-2; name one\n\
         hint:  propel-engine kill <name>  or  propel-engine kill --all\n"
    );
    assert_eq!(d.fake.state().instances.len(), 2, "nothing was killed");
    let r = d.run(&["kill", "--all"]);
    assert_eq!(r.out, "✓ Stopped lp-demo-1\n✓ Stopped lp-demo-2\n");
    d.run(&["-q", "spawn", "lp-demo"]);
    let r = d.run(&["kill"]);
    assert_eq!(
        (r.code, r.out.as_str()),
        (0, "✓ Stopped lp-demo-1\n"),
        "{}",
        r.err
    );
    assert!(d.fake.state().instances.is_empty());
    let r = d.run_term(&["kill", "--all"], crate::testkit::COLOR);
    assert_eq!(r.out, "No instances to kill.\n");
}

// ---- snapshots -----------------------------------------------------------------------------

#[test]
fn snapshots_ls_and_inspect_render_the_daemons_view() {
    let d = Daemon::start();
    let r = d.run(&["--json", "snapshots", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json(), json!([serde_json::to_value(fake::snapshot()).unwrap()]));
    let mut broken = fake::snapshot();
    broken.manifest =
        json!({"id": "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X", "state": "broken", "error": "no manifest"})
            .as_object()
            .cloned()
            .unwrap();
    broken.eligible = false;
    broken.hot_state = None;
    d.fake.state().snapshots.push(broken);
    let r = d.run(&["snapshots", "ls"]);
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(
        lines[0], "NAME              SERVER      TIER      SIZE     RESTORED  EXPIRES",
        "{}",
        r.out
    );
    let left = crate::ui::until("2026-12-16T14:02:00Z".parse().unwrap(), jiff::Timestamp::now());
    assert_eq!(
        lines[1],
        format!("lp-demo           Paper 26.3  hot/disk  522 MiB  –         {left}")
    );
    assert_eq!(
        lines[2],
        "snp_01JF7Q3XKZ8T  –           broken    –        –         no manifest"
    );
    let v = d.run(&["-v", "snapshots", "ls"]);
    assert!(v.out.contains(&format!("{SNAPSHOT_ID}  lp-demo")), "{}", v.out);
    assert!(v.out.contains("2026-12-16 14:02"), "{}", v.out);
    assert_eq!(d.calls().last().unwrap(), "list_snapshots");
    assert_eq!(d.run(&["snapshots", "ls", "--bases"]).out, r.out);
    assert_eq!(d.calls().last().unwrap(), "list_snapshots bases");

    let r = d.run(&["--json", "snapshots", "inspect", "lp-demo"]);
    assert_eq!(r.json(), serde_json::to_value(fake::snapshot()).unwrap());
    let r = d.run(&["snapshots", "inspect", "lp-demo"]);
    assert!(
        r.out
            .starts_with(&format!("{SNAPSHOT_ID} (lp-demo)  ready, eligible\n")),
        "{}",
        r.out
    );
    assert!(r.out.contains("\n  hot       hugetlbfs (present)\n"), "{}", r.out);
    let v = d.run(&["-v", "snapshots", "inspect", "lp-demo"]);
    assert!(
        v.out.contains(&format!(
            "\n  hot       hugetlbfs /run/propel/hugetlbfs/{SNAPSHOT_ID}.mem (present)\n"
        )),
        "{}",
        v.out
    );
    d.fake.state().snapshots[0].hot_state = Some("missing".into());
    let r = d.run(&["snapshots", "inspect", "lp-demo"]);
    assert!(
        r.out
            .contains("(evicted: `propel-engine snapshots warm lp-demo` restores it)"),
        "{}",
        r.out
    );
    let r = d.run(&["--json", "snapshots", "inspect", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
}

#[test]
fn snapshots_rm_is_refused_while_in_use_unless_forced() {
    let d = with_instances(1);
    let r = d.run(&["--json", "snapshots", "rm", "lp-demo"]);
    assert_eq!(r.code, ErrorCode::InUse.exit_code(), "{}", r.err);
    let e = r.error().error;
    assert_eq!(e.code, ErrorCode::InUse);
    assert_eq!(e.details.unwrap()["dependents"], json!([I1]));
    let r = d.run(&["snapshots", "rm", "lp-demo", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, format!("✓ Removed {SNAPSHOT_ID} (1.0 GiB)\n"));
    assert!(d.fake.state().instances.is_empty(), "its instances went first");
    d.fake.state().snapshots.push(fake::snapshot());
    let r = d.run(&["--json", "snapshots", "rm", SNAPSHOT_ID]);
    assert_eq!(
        r.json(),
        json!({"removed": [SNAPSHOT_ID], "freed_bytes": 1u64 << 30})
    );
    d.fake.state().snapshots.push(fake::snapshot());
    assert_eq!(d.run(&["-q", "snapshots", "rm", "lp-demo"]).out, "");
    let two = PruneResponse {
        removed: vec!["snp_a".into(), "snp_b".into()],
        freed_bytes: 3 << 20,
    };
    let plain = crate::ui::Style::PLAIN;
    assert_eq!(
        crate::snapshots::rm_lines(&two, plain),
        ["✓ Removed snp_a", "✓ Removed snp_b", "  3 MiB freed"]
    );
    let none = PruneResponse {
        removed: vec![],
        freed_bytes: 0,
    };
    assert!(crate::snapshots::rm_lines(&none, plain).is_empty());
    assert_eq!(d.run(&["snapshots", "rm", "lp-demo"]).code, 5);
}

#[test]
fn snapshots_prune_and_warm_render_the_reports() {
    let d = Daemon::start();
    let r = d.run(&[
        "--json",
        "snapshots",
        "prune",
        "--expired",
        "--stale",
        "--keep-last",
        "2",
        "--dry-run",
        "--verify",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.json(),
        json!({
            "removed": ["images/sha256-ab.ext4"],
            "freed_bytes": 1048576,
            "dry_run": true,
            "details": [{"what": "images/sha256-ab.ext4", "reason": "unreferenced", "bytes": 1048576}],
            "kept": [SNAPSHOT_ID],
            "warnings": []
        })
    );
    assert!(
        d.calls().contains(
            &r#"prune {"expired":true,"stale":true,"keep_last":2,"dry_run":true,"verify":true}"#.to_owned()
        ),
        "{:?}",
        d.calls()
    );
    let r = d.run(&["snapshots", "prune"]);
    assert_eq!(
        r.out,
        "Removed 1 item(s), 1 MiB; 1 snapshot(s) kept\n  unreferenced   images/sha256-ab.ext4 (1 MiB)\n"
    );
    // Plain prune removes expired and stale snapshots (asked for explicitly too, so a daemon
    // that predates the default does the same); `--keep-*` opt out.
    assert_eq!(
        d.calls().last().unwrap(),
        r#"prune {"expired":true,"stale":true,"dry_run":false,"verify":false}"#
    );
    d.run(&["snapshots", "prune", "--keep-stale", "--keep-expired"]);
    assert_eq!(
        d.calls().last().unwrap(),
        r#"prune {"expired":false,"stale":false,"keep_expired":true,"keep_stale":true,"dry_run":false,"verify":false}"#
    );
    d.run(&["snapshots", "prune", "--keep-stale"]);
    assert_eq!(
        d.calls().last().unwrap(),
        r#"prune {"expired":true,"stale":false,"keep_stale":true,"dry_run":false,"verify":false}"#
    );
    // A grace only when asked for (the daemon's default otherwise).
    d.run(&["snapshots", "prune", "--grace", "0s"]);
    assert_eq!(
        d.calls().last().unwrap(),
        r#"prune {"expired":true,"stale":true,"dry_run":false,"verify":false,"grace_s":0}"#
    );
    d.run(&["snapshots", "prune", "--grace", "1h"]);
    assert!(d.calls().last().unwrap().ends_with(r#""grace_s":3600}"#));
    // The old flags, now the default, contradict their opt-outs.
    let r = d.run(&["snapshots", "prune", "--stale", "--keep-stale"]);
    assert_eq!(r.code, 2, "{}", r.err);
    let r = d.run(&["snapshots", "prune", "--expired", "--keep-expired"]);
    assert_eq!(r.code, 2, "{}", r.err);
    assert_eq!(d.run(&["-q", "snapshots", "prune"]).out, "");

    let r = d.run(&["--json", "snapshots", "warm", "lp-demo"]);
    assert_eq!(
        r.json(),
        json!({
            "id": SNAPSHOT_ID,
            "rehydrated": true,
            "hot": {"kind": "hugetlbfs", "path": format!("/run/propel/hugetlbfs/{SNAPSHOT_ID}.mem")},
            "verified_chunks": 3,
            "timings_ms": {"warm": 120.0}
        })
    );
    let r = d.run(&["snapshots", "warm", "lp-demo"]);
    assert_eq!(
        r.out,
        "✓ lp-demo  warmed  3 chunks verified · hugetlbfs  120 ms\n"
    );
    assert_eq!(r.err, "", "no spinner off a terminal");
    let r = d.run(&["-v", "snapshots", "warm", "lp-demo"]);
    assert!(r.out.contains(" hugetlbfs /run/propel/hugetlbfs/"), "{}", r.out);
    assert_eq!(d.run(&["-q", "snapshots", "warm", "lp-demo"]).out, "");
    assert_eq!(d.run(&["snapshots", "warm", "nope"]).code, 5);
}

// ---- build ---------------------------------------------------------------------------------

fn recipe_dir(d: &Daemon) -> std::path::PathBuf {
    let r = d.path().join("proj");
    std::fs::create_dir_all(r.join("plugins")).unwrap();
    std::fs::write(r.join("plugins/a.jar"), b"PK-a").unwrap();
    std::fs::create_dir_all(r.join("config")).unwrap();
    std::fs::write(r.join("config/extra.yml"), b"motd: hi\n").unwrap();
    std::fs::write(
        r.join("propel.toml"),
        "name = \"lp-demo\"\nplugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n\
         [[files]]\nsrc = \"config/extra.yml\"\ndest = \"config/extra.yml\"\n",
    )
    .unwrap();
    r
}

#[test]
fn build_uploads_local_inputs_streams_progress_and_writes_the_lock() {
    let d = Daemon::start();
    let dir = recipe_dir(&d);
    let p = dir.to_str().unwrap();
    let r = d.run(&[
        "--json",
        "build",
        p,
        "--name",
        "lp-demo",
        "--store",
        "memory",
        "--max-age",
        "2h",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let mut want = serde_json::to_value(fake::snapshot()).unwrap();
    want["lock"] = serde_json::to_value(fake::lock()).unwrap();
    want["lock_changed"] = json!(true);
    assert_eq!(r.json(), want, "the daemon's snapshot as it is");
    assert_eq!(
        r.err, "[resolve] resolving the recipe\n[boot] booting\n",
        "progress only, on stderr"
    );
    // The lock it resolved, next to the recipe.
    assert_eq!(
        crate::build::read_lock(&dir.join("propel.lock")).unwrap(),
        Some(fake::lock())
    );
    let calls = d.calls();
    let puts = calls.iter().filter(|c| c.starts_with("put_blob ")).count();
    assert_eq!(puts, 2, "the jar and the file: {calls:?}");
    // Each asked for before its upload and again after them all (its prune grace from then).
    let heads = calls.iter().filter(|c| c.starts_with("open_blob ")).count();
    assert_eq!(heads, 4, "{calls:?}");
    let req = d.fake.state().last_build.clone().unwrap();
    assert_eq!(req.name.as_deref(), Some("lp-demo"));
    assert_eq!(req.store, propel_proto::api::Store::Memory);
    assert_eq!(req.max_age_s, Some(7200));
    assert!(req.lock.is_none() && !req.locked && !req.force);
    assert_eq!(
        req.origin.as_deref(),
        Some(dir.join("propel.toml").to_str().unwrap())
    );
    let inputs = req.inputs.unwrap();
    assert_eq!(inputs.plugins[&0][0].name, "a.jar");
    assert_eq!(inputs.files.len(), 1);
    assert_eq!(
        req.recipe["server"]["type"], "paper@26.3",
        "the recipe as JSON, expanded"
    );

    // Again: nothing to upload, the lock goes along, and the daemon says it's cached.
    let r = d.run(&["build", p, "--locked"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "✓ lp-demo  up to date (cached)\n");
    assert!(
        !r.out.contains("wrote "),
        "an unchanged lock isn't rewritten: {}",
        r.out
    );
    let calls = d.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("put_blob ")).count(),
        2,
        "{calls:?}"
    );
    let req = d.fake.state().last_build.clone().unwrap();
    assert!(req.locked);
    assert_eq!(req.lock.unwrap(), serde_json::to_value(fake::lock()).unwrap());

    // A new build with --force: the summary and where the lock went.
    std::fs::remove_file(dir.join("propel.lock")).unwrap();
    let r = d.run(&["build", p, "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with("✓ lp-demo  snapshot ready  1.3 GiB  "),
        "{}",
        r.out
    );
    assert!(
        r.out
            .ends_with(&format!("\n  wrote {}\n", dir.join("propel.lock").display())),
        "{}",
        r.out
    );
    let r = d.run(&["-q", "build", p, "--force"]);
    assert_eq!(r.out, format!("{SNAPSHOT_ID}\n"));
    assert_eq!(r.err, "", "-q hides progress");
    // A changed jar is uploaded again, and a human sees it.
    std::fs::write(dir.join("plugins/a.jar"), b"PK-v2").unwrap();
    let r = d.run(&["build", p, "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.err.starts_with("[upload] plugins[0] a.jar (5 B)\n[resolve]"),
        "{}",
        r.err
    );
}

#[test]
fn build_ignores_the_dev_table() {
    let d = Daemon::start();
    let dir = recipe_dir(&d);
    let p = dir.to_str().unwrap();
    let r = d.run(&["build", p]);
    assert_eq!(r.code, 0, "{}", r.err);
    let without = d.fake.state().last_build.clone().unwrap();
    let lock = std::fs::read(dir.join("propel.lock")).unwrap();

    let toml = dir.join("propel.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    std::fs::write(
        &toml,
        format!("{text}[dev]\nname = \"x\"\nbuild = \"make jar\"\n"),
    )
    .unwrap();
    // The lock from before still fits, and the daemon is sent the same recipe and name.
    let r = d.run(&["build", p, "--locked"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let with = d.fake.state().last_build.clone().unwrap();
    assert_eq!((with.recipe, with.name), (without.recipe, without.name));
    assert_eq!(std::fs::read(dir.join("propel.lock")).unwrap(), lock);
}

#[test]
fn build_failures_keep_their_codes() {
    let d = Daemon::start();
    let dir = recipe_dir(&d);
    let p = dir.to_str().unwrap();
    d.fake.state().fail.insert(
        "build",
        propel_core::PropelError::Reported(ErrorObject::new(ErrorCode::BootFailed, "Paper never got ready")),
    );
    let r = d.run(&["--json", "build", p]);
    assert_eq!(r.code, 9, "{}", r.err);
    assert_eq!(r.error().error.code, ErrorCode::BootFailed);
    assert_eq!(r.out, "");
    // A failed upload stops the build before it starts.
    std::fs::write(dir.join("plugins/a.jar"), b"PK-changed").unwrap();
    d.fake.state().fail.clear();
    d.fake.state().fail.insert(
        "put_blob",
        propel_core::PropelError::InvalidArgument("bad body".into()),
    );
    let r = d.run(&["--json", "build", p]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    assert_eq!(
        d.calls().iter().filter(|c| *c == "build").count(),
        1,
        "only the first: {:?}",
        d.calls()
    );
    // A store held past the wait refuses the HEAD, bodiless: still `in_use` for the store.
    d.fake.state().fail.clear();
    d.fake.state().fail.insert(
        "open_blob",
        propel_core::PropelError::InUse {
            kind: "store".into(),
            id: "/var/lib/propel".into(),
            dependents: vec!["a prune".into()],
        },
    );
    let r = d.run(&["--json", "build", p]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InUse));
    assert_eq!(r.error().error.details.unwrap()["kind"], "store");
    d.fake.state().fail.clear();
    // Recipe errors never reach the daemon.
    std::fs::write(dir.join("propel.toml"), "[server]\ntype = \"paper@26.3\"\n").unwrap();
    let before = d.calls().len();
    assert_eq!(d.run(&["build", p]).code, 2);
    assert_eq!(d.calls().len(), before);
}

#[test]
fn a_build_stream_without_a_result_is_an_error() {
    let mut end = None;
    let mut err = Vec::new();
    {
        let mut sp = crate::ui::Spinner::new(crate::ui::Term::plain(), false, &mut err);
        // A keepalive (no message) prints nothing and keeps reading.
        let keep =
            crate::build::on_event(r#"{"event":"progress","phase":"boot"}"#, &mut sp, &mut end).unwrap();
        assert!(keep && end.is_none());
        assert_eq!(
            crate::build::on_event("{", &mut sp, &mut end).unwrap_err().code(),
            ErrorCode::Internal
        );
    }
    assert!(err.is_empty());
    // Without a result the daemon stopped mid-build: exit 3.
    let d = Daemon::start();
    let dir = recipe_dir(&d);
    d.fake.state().build_phases.clear();
    d.fake.state().fail.insert(
        "build",
        propel_core::PropelError::DaemonUnreachable {
            host: "x".into(),
            message: "gone".into(),
        },
    );
    assert_eq!(d.run(&["build", dir.to_str().unwrap()]).code, 3);
}

#[test]
fn build_names_an_unnamed_recipe_after_its_directory() {
    let d = Daemon::start();
    let dir = d.path().join("My Server");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("propel.toml"),
        "[server]\ntype = \"paper@26.3\"\neula = true\n",
    )
    .unwrap();
    let r = d.run(&["-q", "build", dir.to_str().unwrap()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        d.fake.state().last_build.clone().unwrap().name.as_deref(),
        Some("my-server")
    );
    // A recipe name or --name wins (and the request leaves the recipe's to the daemon).
    let r = d.run(&["-q", "build", dir.to_str().unwrap(), "--name", "other"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        d.fake.state().last_build.clone().unwrap().name.as_deref(),
        Some("other")
    );
    std::fs::write(
        dir.join("propel.toml"),
        "name = \"named\"\n[server]\ntype = \"paper@26.3\"\neula = true\n",
    )
    .unwrap();
    d.run(&["-q", "build", dir.to_str().unwrap()]);
    assert_eq!(d.fake.state().last_build.clone().unwrap().name, None);
}

// ---- transports and exit codes -------------------------------------------------------------

#[test]
fn every_error_code_crosses_the_wire_with_its_exit_code() {
    let d = Daemon::start();
    for code in ErrorCode::ALL {
        let mut o = ErrorObject::new(code, format!("a {code} error"));
        o.retryable = code.exit_code() == 10;
        d.fake
            .state()
            .fail
            .insert("spawn", propel_core::PropelError::Reported(o));
        let r = d.run(&["--json", "spawn", "lp-demo"]);
        assert_eq!(r.code, code.exit_code(), "{code}: {}", r.err);
        let e = r.error().error;
        assert_eq!(
            (e.code, e.message.as_str()),
            (code, format!("a {code} error").as_str())
        );
        let r = d.run(&["spawn", "lp-demo"]);
        let hint = match code {
            ErrorCode::SnapshotStale => "hint:  propel-engine spawn --rebuild-stale\n",
            _ => "",
        };
        assert_eq!(r.err, format!("error[{code}]: a {code} error\n{hint}"));
    }
    let codes: std::collections::BTreeSet<u8> = ErrorCode::ALL.iter().map(|c| c.exit_code()).collect();
    assert_eq!(codes, (1..=10).collect(), "every exit code but 0 is reachable");
}

#[test]
fn without_a_daemon_every_command_exits_3_with_the_fix() {
    let t = tempfile::tempdir().unwrap();
    let ctx = || Ok(crate::Ctx::for_tests(t.path()));
    for args in [
        &["ls"][..],
        &["spawn", "x"],
        &["reset", "x"],
        &["kill", "x"],
        &["exec", "x", "list"],
        &["logs", "x"],
        &["ping", "x"],
        &["snapshots", "ls"],
        &["snapshots", "inspect", "x"],
        &["snapshots", "rm", "x"],
        &["snapshots", "prune"],
        &["snapshots", "warm", "x"],
    ] {
        let r = run_ctx(ctx, args);
        assert_eq!(r.code, 3, "{args:?}: {}", r.err);
        // Windows has no Unix socket to start: its client names the TCP fix instead.
        let fix = if cfg!(target_os = "macos") {
            "(`propel-engine setup` sets one up on this Mac)"
        } else if cfg!(unix) {
            "sudo systemctl start propel.socket"
        } else {
            "reaches daemons over TCP only (`--host http://ADDR`)"
        };
        assert!(r.err.contains(fix), "{args:?}: {}", r.err);
        assert_eq!(r.err.lines().count(), 1, "{}", r.err);
    }
    let r = run_ctx(ctx, &["--json", "--host", "http://127.0.0.1:1", "ls"]);
    assert_eq!(r.code, 3);
    assert_eq!(r.error().error.code, ErrorCode::DaemonUnreachable);
    assert!(r.error().error.message.contains("--http"), "{}", r.err);
}

#[test]
fn http_needs_the_token_and_unix_sockets_are_explicit_too() {
    let d = with_instances(1);
    let http = format!("http://{}", d.http);
    // The token comes from $PROPEL_HOME/api-token.
    let r = d.run(&["--host", &http, "--json", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json(), json!([instance(1, Some("lp-demo-1"))]));
    // $PROPEL_API_TOKEN wins; a wrong one is refused.
    let wrong = || {
        let mut c = d.ctx();
        c.api_token = Some("0".repeat(64));
        Ok(c)
    };
    let r = run_ctx(wrong, &["--host", &http, "--json", "ls"]);
    assert_eq!((r.code, r.error().error.code), (3, ErrorCode::Unauthorized));
    let right = || {
        let mut c = d.ctx();
        c.propel_home = d.path().join("elsewhere");
        c.api_token = Some(d.token.clone());
        Ok(c)
    };
    assert_eq!(run_ctx(right, &["--host", &http, "ls"]).code, 0);
    // No token anywhere: refused too.
    let none = || {
        let mut c = d.ctx();
        c.propel_home = d.path().join("elsewhere");
        c.api_token = None;
        Ok(c)
    };
    let r = run_ctx(none, &["--host", &http, "--json", "ls"]);
    assert_eq!(r.code, 3, "{}", r.err);

    // A Windows client reaches daemons over TCP only.
    if cfg!(not(unix)) {
        return;
    }
    let sock = format!("unix:{}", d.path().join("run/propel.sock").display());
    let other = tempfile::tempdir().unwrap();
    let r = run_ctx(
        || Ok(crate::Ctx::for_tests(other.path())),
        &["--host", &sock, "--json", "ls"],
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json().as_array().unwrap().len(), 1);
}

#[test]
fn names_with_odd_characters_reach_the_daemon_as_one_segment() {
    let d = with_instances(1);
    for arg in ["a/b", "a b", "ä?#"] {
        let r = d.run(&["--json", "kill", arg]);
        assert_eq!(r.code, 5, "{arg}: {}", r.err);
        assert!(r.error().error.message.contains(arg), "{arg}: {}", r.err);
    }
}

#[test]
fn a_spawn_waits_as_long_as_its_restores_capacity_and_rebuild_may_take() {
    use crate::instances::{REBUILD_BUDGET, spawn_budget};
    use std::time::Duration;
    let mut r = CreateInstanceRequest::new("s");
    r.timeout_ms = 30_000;
    assert_eq!(spawn_budget(&r), Duration::from_secs(30));
    r.count = 4;
    r.wait_capacity_ms = 60_000;
    assert_eq!(spawn_budget(&r), Duration::from_secs(4 * 30 + 60));
    r.rebuild_stale = true;
    assert_eq!(spawn_budget(&r), Duration::from_secs(180) + REBUILD_BUDGET);
    r.timeout_ms = u64::MAX;
    assert_eq!(spawn_budget(&r), Duration::from_millis(u64::MAX) + REBUILD_BUDGET);
}

// ---- volumes, hibernate, wake --------------------------------------------------------------

#[test]
fn volumes_create_list_inspect_and_rm() {
    let d = Daemon::start();
    let r = d.run(&["volumes", "ls"]);
    assert_eq!(
        (r.code, r.out.as_str()),
        (
            0,
            "No volumes. propel-engine spawn SNAPSHOT --volume NAME makes one.\n"
        )
    );
    let r = d.run(&["volumes", "create", "lp-demo", "--name", "smp", "--size", "4GiB"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        r.out,
        "✓ Created volume smp (4.0 GiB) from lp-demo\n  spawn: propel-engine spawn --volume smp\n"
    );
    let r = d.run(&["--json", "volumes", "create", "lp-demo"]);
    let unnamed = r.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(
        d.run(&["-q", "volumes", "ls"]).out,
        format!("{}\n{unnamed}\n", fake::volume(1, None, "").id)
    );
    assert_eq!(
        d.run(&["--json", "volumes", "ls"])
            .json()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(d.run(&["volumes", "ls"]).out.starts_with("NAME "));
    let r = d.run(&["volumes", "inspect", "smp"]);
    assert!(r.out.starts_with("smp vol_"), "{}", r.out);
    assert_eq!(
        d.run(&["--json", "volumes", "inspect", "smp"]).json()["name"],
        "smp"
    );
    let r = d.run(&["--json", "volumes", "inspect", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    // A taken name, a size out of range.
    let r = d.run(&["--json", "volumes", "create", "lp-demo", "--name", "smp"]);
    assert_eq!(r.error().error.code, ErrorCode::NameConflict);
    assert_eq!(d.run(&["volumes", "create", "lp-demo", "--size", "0"]).code, 2);
    assert_eq!(d.run(&["volumes", "rm", "smp"]).out, "✓ Deleted volume smp\n");
    let r = d.run(&["--json", "volumes", "rm", &unnamed]);
    assert_eq!(r.json(), json!({"id": unnamed, "instances_removed": []}));
    assert_eq!(d.run(&["-q", "volumes", "rm", "nope"]).code, 5);
    assert!(d.calls().contains(&"create_volume lp-demo".to_owned()));
}

#[test]
fn kill_never_deletes_a_volume_and_rm_needs_force_while_attached() {
    let d = Daemon::start();
    let r = d.run(&["spawn", "lp-demo", "--volume", "world"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        d.fake.state().last_spawn.as_ref().unwrap().volume.as_deref(),
        Some("world")
    );
    // `ls` shows the VOLUME column once an instance has one.
    let r = d.run(&["ls"]);
    let head: Vec<&str> = r.out.lines().next().unwrap().split_whitespace().collect();
    assert_eq!(head, ["NAME", "STATE", "ADDRESS", "SNAPSHOT", "VOLUME", "UPTIME"]);
    assert!(r.out.lines().nth(1).unwrap().contains(" world "), "{}", r.out);
    assert!(d.run(&["-v", "ls"]).out.contains(&fake::volume(1, None, "").id));
    // Attached: refused, exit 2 (in_use).
    let r = d.run(&["--json", "volumes", "rm", "world"]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InUse));
    // Kill: the instance goes, the volume (and its world) stays, free again.
    assert_eq!(d.run(&["kill"]).code, 0);
    let v = d.run(&["--json", "volumes", "inspect", "world"]).json();
    assert_eq!(
        (v["instance"].clone(), v["lease"].clone()),
        (Value::Null, Value::Null)
    );
    let calls = d.calls();
    let killed = calls.iter().position(|c| c.starts_with("kill ")).unwrap();
    assert!(
        !calls[killed..].iter().any(|c| c.starts_with("delete_volume")),
        "{calls:?}"
    );
    // Re-attached without a snapshot, then forced out.
    assert_eq!(d.run(&["spawn", "--volume", "world"]).code, 0);
    let r = d.run(&["volumes", "rm", "world", "--force"]);
    assert_eq!(
        r.out,
        format!(
            "✓ Stopped {}\n✓ Deleted volume world\n",
            fake::instance(2, None, "").id
        )
    );
    // --volume with --count is a usage error.
    assert_eq!(
        d.run(&["spawn", "lp-demo", "--volume", "w", "--count", "2"]).code,
        2
    );
}

#[test]
fn a_spawn_says_when_it_made_a_new_volume_and_when_its_snapshot_went_unused() {
    let d = Daemon::start();
    let r = d.run(&["spawn", "lp-demo", "--volume", "world"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .starts_with("✓ Created volume world from lp-demo (a new world)\n"),
        "{}",
        r.out
    );
    d.run(&["kill"]);
    // Re-attached with a snapshot named: it says the volume's own world is used.
    let r = d.run(&["spawn", "lp-demo", "--volume", "world"]);
    assert!(!r.out.contains("Created"), "{}", r.out);
    assert!(
        r.out
            .starts_with("  volume world already exists: its own world is used, not lp-demo's\n"),
        "{}",
        r.out
    );
    d.run(&["kill"]);
    // Without one, or with -q / --json, neither.
    let r = d.run(&["spawn", "--volume", "world"]);
    assert!(!r.out.contains("volume world"), "{}", r.out);
    d.run(&["kill"]);
    // -q asks nothing; a lookup that fails says nothing (the spawn decides).
    let asked = d.calls().iter().filter(|c| c.starts_with("get_volume")).count();
    let r = d.run(&["-q", "spawn", "lp-demo", "--volume", "w2"]);
    assert!(!r.out.contains("Created"), "{}", r.out);
    assert_eq!(
        d.calls().iter().filter(|c| c.starts_with("get_volume")).count(),
        asked
    );
    d.run(&["kill", "--all"]);
    d.fake
        .state()
        .fail
        .insert("get_volume", propel_core::PropelError::Internal("x".into()));
    let r = d.run(&["spawn", "lp-demo", "--volume", "w3"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(!r.out.contains("volume w3"), "{}", r.out);
}

#[test]
fn hibernate_streams_its_phases_and_wake_brings_it_back() {
    let d = Daemon::start();
    d.run(&["spawn", "lp-demo", "--volume", "w", "--name", "smp"]);
    // Reset is refused for a volume-backed instance (exit 6, the reason and what to do).
    let r = d.run(&["--json", "reset", "smp"]);
    assert_eq!((r.code, r.error().error.code), (6, ErrorCode::DurableIneligible));
    // Players connected: refused unless --kick.
    d.fake.state().players.insert(I1.into(), 1);
    let r = d.run(&["--json", "hibernate"]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InUse));
    let r = d.run(&["sleep", "smp", "--kick"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(lines[0], "✓ smp asleep   1300 ms");
    assert_eq!(lines[1], "  flush 40 ms · snapshot 300 ms · compress 900 ms");
    assert_eq!(lines[2], "  wake: propel-engine wake smp");
    assert!(
        d.calls().contains(&"hibernate smp players=Kick".to_owned()),
        "{:?}",
        d.calls()
    );
    // Asleep: listed by plain `ls`, and the only one `wake` picks.
    let r = d.run(&["--json", "ls"]);
    assert_eq!(r.json()[0]["state"], "asleep");
    let r = d.run(&["wake", "--clock-offset", "+7d"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.starts_with("✓ smp"), "{}", r.out);
    assert!(
        d.calls()
            .contains(&"wake smp clock_offset_ms=Some(604800000)".to_owned()),
        "{:?}",
        d.calls()
    );
    // Nothing asleep now; a --json hibernate is the instance; -q its id.
    let r = d.run(&["--json", "wake"]);
    assert_eq!(
        (r.code, r.error().error.details.unwrap()["hint"].clone()),
        (5, json!("propel-engine hibernate"))
    );
    let r = d.run(&["--json", "hibernate", "smp"]);
    assert_eq!(r.json()["state"], "asleep");
    assert_eq!(d.run(&["-q", "wake", "smp"]).out, format!("{I1}\n"));
    assert_eq!(d.run(&["-q", "hibernate", "smp"]).out, format!("{I1}\n"));
    // A wake that had to boot the world says so, and whatever the daemon says is why; one that restored
    // says nothing of the kind.
    const BOOTED: &str = "started from its saved world, not from its memory";
    d.fake.state().cold_boot = Some("its kernel is another".into());
    let r = d.run(&["wake", "smp"]);
    assert_eq!(
        r.out.lines().nth(1).unwrap(),
        format!("  {BOOTED}: its kernel is another"),
        "{}",
        r.out
    );
    d.run(&["hibernate", "smp"]);
    let why = &d.run(&["--json", "wake", "smp"]).json()["cold_boot_reason"];
    assert_eq!(why, "its kernel is another");
    d.run(&["hibernate", "smp"]);
    d.fake.state().cold_boot = None;
    let r = d.run(&["wake", "smp"]);
    assert!(r.out.starts_with("✓ smp") && !r.out.contains(BOOTED), "{}", r.out);
    // A busy server isn't put to sleep: worth another try, and said as such.
    let busy = propel_core::vm::silent(I1, std::time::Duration::from_secs(10));
    d.fake.state().fail.insert("hibernate", busy);
    let r = d.run(&["--json", "hibernate", "smp"]);
    assert_eq!((r.code, r.error().error.code), (4, ErrorCode::ServerBusy));
    assert!(
        r.error().error.message.contains("answer a status ping"),
        "{}",
        r.err
    );
    d.fake.state().fail.clear();
    d.run(&["hibernate", "smp"]);
    // Two asleep: wake needs a name.
    d.run(&["spawn", "lp-demo", "--volume", "w2", "--name", "b"]);
    d.run(&["hibernate", "b"]);
    let r = d.run(&["--json", "wake"]);
    assert_eq!(r.error().error.details.unwrap()["instances"], json!(["smp", "b"]));
    // Without a volume: durable_ineligible.
    d.run(&["spawn", "lp-demo", "--name", "plain"]);
    let r = d.run(&["--json", "hibernate", "plain"]);
    assert_eq!(r.error().error.code, ErrorCode::DurableIneligible);
}

#[test]
fn a_kill_whose_save_fails_is_refused_unless_forced() {
    let d = Daemon::start();
    d.run(&["spawn", "lp-demo", "--volume", "w", "--name", "smp"]);
    d.run(&["spawn", "lp-demo", "--name", "plain"]);
    d.fake.state().fail.insert(
        "kill_flush",
        propel_core::PropelError::FlushFailed {
            message: "smp's world could not be saved, so it is still running".into(),
        },
    );
    // Exit 9, the instance still listed; one without a volume has nothing to save.
    let r = d.run(&["kill", "smp", "plain"]);
    assert_eq!(r.code, 9, "{}", r.err);
    assert_eq!(r.out, "✓ Stopped plain\n");
    assert!(r.err.starts_with("error[flush_failed]: "), "{}", r.err);
    assert_eq!(d.run(&["--json", "ls"]).json()[0]["name"], "smp");
    // --force stops it with what its volume holds; the volume stays.
    let r = d.run(&["kill", "smp", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        d.calls().contains(&"kill smp --force".to_owned()),
        "{:?}",
        d.calls()
    );
    assert_eq!(d.run(&["--json", "ls"]).json(), json!([]));
    assert_eq!(d.run(&["--json", "volumes", "ls"]).json()[0]["name"], "w");
}

#[test]
fn an_asleep_instance_lists_its_wake_on_join_address() {
    let d = Daemon::start();
    let r = d.run(&["spawn", "lp-demo", "--volume", "w", "--name", "smp"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let last = d.fake.state().last_spawn.clone().unwrap();
    assert!(last.wake.is_none());
    let live = d.run(&["--json", "ls"]).json()[0].clone();
    let address = live["ports"][0]["host"].as_str().unwrap().to_owned();
    d.run(&["hibernate", "smp"]);
    // Asleep: no ports, but the gateway answers on the same address.
    let r = d.run(&["ls"]);
    let row = r.out.lines().nth(1).unwrap();
    assert!(row.contains("asleep") && row.contains(&address), "{}", r.out);
    let j = d.run(&["--json", "ls"]).json();
    assert_eq!(j[0]["wake"]["gateway"], address.as_str());
    // Without wake on join an asleep instance has no address.
    d.run(&[
        "spawn",
        "lp-demo",
        "--volume",
        "w2",
        "--name",
        "b",
        "--no-wake-on-join",
    ]);
    assert_eq!(
        d.fake
            .state()
            .last_spawn
            .as_ref()
            .unwrap()
            .wake
            .as_ref()
            .map(|w| w.on_join),
        Some(false)
    );
    d.run(&["hibernate", "b"]);
    let r = d.run(&["ls"]);
    let row = r.out.lines().find(|l| l.starts_with("b ")).unwrap();
    assert!(row.contains("–"), "{}", r.out);
}

#[test]
fn a_hibernate_stream_without_a_result_is_an_error() {
    let d = Daemon::start();
    d.run(&["spawn", "lp-demo", "--volume", "w"]);
    d.fake.state().fail.insert(
        "hibernate",
        propel_core::PropelError::FlushFailed {
            message: "no [PropelFlush] done within 60 s".into(),
        },
    );
    let r = d.run(&["--json", "hibernate"]);
    assert_eq!((r.code, r.error().error.code), (9, ErrorCode::FlushFailed));
}

#[test]
fn a_volume_spawn_and_a_wake_wait_for_a_cold_boot() {
    // Of 8 GiB, all of it in small pieces.
    let cold_boot = 300 + 3 * 86;
    let mut req = CreateInstanceRequest::new("s");
    let plain = crate::instances::spawn_budget(&req);
    req.volume = Some("w".into());
    let more = crate::instances::spawn_budget(&req) - plain;
    assert_eq!((more - crate::instances::VOLUME_BUDGET).as_secs(), cold_boot);
    let w = propel_proto::api::WakeRequest::default();
    assert_eq!(crate::instances::wake_budget(&w).as_secs(), cold_boot + 60);
}

// ---- snap / metadata -----------------------------------------------------------------------

#[test]
fn snap_checkpoints_the_only_instance_and_forks() {
    let d = Daemon::start();
    let r = d.run(&["snap"]);
    assert_eq!(r.code, 5, "no instance: {}", r.err);
    assert!(r.err.ends_with("hint:  propel-engine spawn\n"), "{}", r.err);

    d.run(&["spawn", "lp-demo", "--name", "a"]);
    d.fake.state().players.insert(I1.to_owned(), 2);
    let r = d.run(&[
        "--json",
        "snap",
        "--name",
        "midgame",
        "--fork",
        "1",
        "--timeout",
        "5s",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["snapshot"]["name"], "midgame");
    assert_eq!(v["snapshot"]["lineage"]["instance"], I1);
    assert_eq!(
        (v["instance"]["id"].as_str(), v["instance"]["slot"].as_u64()),
        (Some(I2), Some(0))
    );
    assert_eq!(v["forks"][0]["name"], "midgame-1");
    assert_eq!(v["transferred"], 2);
    assert_eq!(
        d.fake.state().last_checkpoint.clone().unwrap(),
        propel_proto::api::CheckpointRequest {
            name: Some("midgame".into()),
            spawn: 1,
            timeout_ms: 5000,
            prep: false,
            restore_successor: true,
        }
    );

    // The alias; the human output names the snapshot, the instance that carries on, the forks.
    let r = d.run(&["checkpoint", "a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(lines[0], "✓ midgame-snap-1   snapshot of a · 900 ms blink");
    assert_eq!(lines[1], "⟳ a   127.0.0.1:25600   carries on");
    assert_eq!(
        lines[2],
        "  rollback: propel-engine reset a   spawn: propel-engine spawn midgame-snap-1"
    );
    let r = d.run(&["-v", "snap", "a", "--fork", "1"]);
    assert!(r.out.contains("✓ midgame-snap-2-1 "), "{}", r.out);
    assert!(
        r.out
            .contains(" · stage 150.0 ms · prep – · drain – · snapshot 700.0 ms · "),
        "{}",
        r.out
    );
    // `--prep`: asked for, run before the drain.
    let r = d.run(&["-v", "snap", "a", "--prep"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(d.fake.state().last_checkpoint.clone().unwrap().prep);
    assert!(r.out.contains(" · prep 1200.0 ms · drain – · "), "{}", r.out);
    let r = d.run(&["-q", "snap", "a"]);
    assert!(
        r.out.starts_with("snp_") && r.out.lines().count() == 1,
        "{}",
        r.out
    );

    // An answer without a successor (the CLI never asks for one): nothing carries on, and there
    // is nothing to roll back.
    let mut v = d.run(&["--json", "snap", "a", "--name", "layer"]).json();
    v.as_object_mut().unwrap().remove("instance").unwrap();
    v["timings_ms"].as_object_mut().unwrap().remove("blink");
    let layer = serde_json::from_value(v).unwrap();
    assert_eq!(
        crate::instances::snapped_lines(&layer, crate::ui::Style::PLAIN, false),
        ["✓ layer   snapshot", "  spawn: propel-engine spawn layer"]
    );

    // Forks that failed: everything else printed, the forks' error is the exit code.
    d.fake.state().fork_error = Some(ErrorObject::new(ErrorCode::CapacityExhausted, "no room"));
    let r = d.run(&["--json", "snap", "a", "--fork", "1"]);
    assert_eq!(r.code, 7, "{}", r.err);
    assert_eq!(r.json()["forks"], json!([]));
    assert_eq!(r.error().error.message, "no room");

    // Several running: name one.
    d.run(&["spawn", "lp-demo"]);
    let r = d.run(&["snap"]);
    assert!(
        r.err.ends_with("\nhint:  propel-engine snap <name>\n"),
        "{}",
        r.err
    );
}

#[test]
fn metadata_on_spawn_and_metadata_set() {
    let d = Daemon::start();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("meta.json");
    std::fs::write(&file, r#"{"team": "red"}"#).unwrap();
    let at = format!("@{}", file.display());
    let r = d.run(&["spawn", "lp-demo", "--name", "a", "--metadata", &at]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        d.fake.state().last_spawn.clone().unwrap().metadata,
        Some(json!({"team": "red"}))
    );
    let r = d.run(&["spawn", "lp-demo", "--metadata", "{nope"]);
    assert_eq!(r.code, 2);
    assert!(
        r.err.contains("metadata in the argument is not JSON"),
        "{}",
        r.err
    );
    let r = d.run(&["spawn", "lp-demo", "--metadata", "@/nonexistent/m.json"]);
    assert!(
        r.err.contains("reading metadata from /nonexistent/m.json"),
        "{}",
        r.err
    );

    // `metadata set`: the only instance, or a named one.
    let r = d.run(&["--json", "metadata", "set", r#"{"team": "blue"}"#]);
    assert_eq!((r.code, r.json()), (0, json!({"version": 2})), "{}", r.err);
    assert_eq!(d.fake.state().metadata[I1], (json!({"team": "blue"}), 2));
    let r = d.run(&["metadata", "set", "a", &at]);
    assert_eq!(r.out, "✓ a   metadata version 3\n");
    let r = d.run(&["-q", "metadata", "set", "a", "[]"]);
    assert_eq!(r.out, "4\n");
    let r = d.run(&["metadata", "set", "nope", "{}"]);
    assert_eq!(r.code, 5);
    let big = format!(r#"{{"x": "{}"}}"#, "y".repeat(64 << 10));
    let r = d.run(&["--json", "metadata", "set", "a", &big]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
}

#[test]
fn snap_names_the_players_it_transferred() {
    let d = Daemon::start();
    d.run(&["spawn", "lp-demo", "--name", "a"]);
    d.fake.state().players.insert(I1.to_owned(), 1);
    let r = d.run(&["snap", "a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .lines()
            .nth(1)
            .unwrap()
            .ends_with("carries on · 1 player transferred"),
        "{}",
        r.out
    );
    d.fake.state().players.insert(I2.to_owned(), 3);
    let r = d.run(&["snap", "a"]);
    assert!(r.out.contains("carries on · 3 players transferred"), "{}", r.out);
    // Forks that never ran report nothing: no fork_error without `--fork`.
    d.fake.state().fork_error = Some(ErrorObject::new(ErrorCode::CapacityExhausted, "no room"));
    let r = d.run(&["--json", "snap", "a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.json().get("fork_error").is_none(), "{}", r.out);
}

/// The fast path says nothing of its memory; a checkpoint that was short of room says what it did.
#[test]
fn snap_says_when_it_was_short_of_memory() {
    use propel_proto::api::{CheckpointHot, CheckpointMemory, DumpStaging};
    let d = Daemon::start();
    d.run(&["spawn", "lp-demo", "--name", "a"]);
    let mut memory = CheckpointMemory {
        hot: CheckpointHot::Fresh,
        staging: DumpStaging::Ram,
        changed_bytes: 1 << 30,
    };
    let mut snap = |hot, staging| {
        (memory.hot, memory.staging) = (hot, staging);
        d.fake.state().checkpoint_memory = Some(memory);
        let r = d.run(&["snap", "a"]);
        assert_eq!(r.code, 0, "{}", r.err);
        r.out
    };
    let fast = snap(CheckpointHot::Fresh, DumpStaging::Ram);
    assert_eq!(fast.lines().count(), 3, "{fast}");
    let out = snap(CheckpointHot::Parent, DumpStaging::Disk);
    assert_eq!(
        out.lines().nth(2).unwrap(),
        "  short of memory: staged on disk, and took over its parent snapshot's hot tier, which re-warms \
         from disk when next used"
    );
    let out = snap(CheckpointHot::Parent, DumpStaging::Ram);
    assert!(out.contains("  short of memory: took over its parent"), "{out}");
    let out = snap(CheckpointHot::Fresh, DumpStaging::Disk);
    assert!(out.contains("\n  short of memory: staged on disk\n"), "{out}");
    let r = d.run(&["--json", "snap", "a"]);
    assert_eq!(
        r.json()["memory"],
        json!({"hot": "fresh", "staging": "disk", "changed_bytes": 1u64 << 30})
    );
}

#[test]
fn snap_and_metadata_refuse_a_starting_instance() {
    let d = Daemon::start();
    let r = d.run(&["spawn", "lp-demo", "--name", "a", "--wait", "none"]);
    assert_eq!(r.code, 0, "{}", r.err);
    // Not running yet: nothing to checkpoint (404 → exit 5), metadata only for a ready guest.
    let r = d.run(&["--json", "snap", "a"]);
    assert_eq!(
        (r.code, r.error().error.code),
        (5, ErrorCode::NotFound),
        "{}",
        r.err
    );
    let r = d.run(&["--json", "metadata", "set", "a", "{}"]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InUse), "{}", r.err);
}

#[test]
fn metadata_versions_grow_across_reset_and_snap() {
    let d = Daemon::start();
    d.run(&["spawn", "lp-demo", "--name", "a", "--metadata", r#"{"n": 1}"#]);
    assert_eq!(d.fake.state().metadata[I1], (json!({"n": 1}), 1));
    // A reset's successor keeps the metadata, one version up.
    let r = d.run(&["--json", "reset", "a"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(d.fake.state().metadata[I2], (json!({"n": 1}), 2));
    let r = d.run(&["--json", "metadata", "set", "a", r#"{"n": 2}"#]);
    assert_eq!(r.json(), json!({"version": 3}));
    // A checkpoint records the version its guest served; the successor, its forks and a fresh
    // spawn of it all push past it.
    let r = d.run(&["--json", "snap", "a", "--name", "mid", "--fork", "1"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v = r.json();
    assert_eq!(v["snapshot"]["lineage"]["metadata_version"], 3);
    let st = d.fake.state();
    let succ = v["instance"]["id"].as_str().unwrap();
    let fork = v["forks"][0]["id"].as_str().unwrap();
    assert_eq!(st.metadata[succ], (json!({"n": 2}), 4));
    assert_eq!(st.metadata[fork], (json!({"n": 2}), 4));
    drop(st);
    let r = d.run(&["--json", "spawn", "mid", "--name", "fresh"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let fresh = r.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(d.fake.state().metadata[&fresh], (json!({}), 4));
}

#[test]
fn metadata_files_are_read_bounded_and_checked() {
    let d = Daemon::start();
    d.run(&["spawn", "lp-demo", "--name", "a"]);
    let dir = tempfile::tempdir().unwrap();
    // `@` alone names no file.
    let r = d.run(&["metadata", "set", "a", "@"]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("reading metadata from :"), "{}", r.err);
    // Not JSON: the file is named.
    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, "{nope").unwrap();
    let r = d.run(&["metadata", "set", "a", &format!("@{}", bad.display())]);
    assert_eq!(r.code, 2);
    assert!(
        r.err
            .contains(&format!("metadata in {} is not JSON", bad.display())),
        "{}",
        r.err
    );
    // Pretty-printed past 64 KiB is read (the daemon checks the compact size)…
    let pretty = dir.path().join("pretty.json");
    std::fs::write(&pretty, format!("{{{}\"k\": 1}}", " ".repeat(200 << 10))).unwrap();
    let r = d.run(&[
        "--json",
        "metadata",
        "set",
        "a",
        &format!("@{}", pretty.display()),
    ]);
    assert_eq!((r.code, r.json()), (0, json!({"version": 2})), "{}", r.err);
    // …but never more than 1 MiB.
    let huge = dir.path().join("huge.json");
    std::fs::write(&huge, " ".repeat((1 << 20) + 1)).unwrap();
    let r = d.run(&["metadata", "set", "a", &format!("@{}", huge.display())]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("is over 1024 KiB"), "{}", r.err);
    assert_eq!(d.fake.state().metadata[I1].1, 2);
}

// ---- network groups ----------------------------------------------------------------------------

#[test]
fn network_create_list_inspect_and_rm() {
    let d = Daemon::start();
    let r = d.run(&["network", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with("No networks. propel-engine network create"),
        "{}",
        r.out
    );
    for name in ["velocity", "lobby", "games"] {
        assert_eq!(d.run(&["spawn", "lp-demo", "--name", name]).code, 0);
    }
    let r = d.run(&[
        "network",
        "create",
        "hub",
        "--proxy",
        "velocity",
        "--backend",
        "lobby=lobby",
        "--backend",
        "games=games",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let lobby = fake::instance(2, None, "").id;
    let games = fake::instance(3, None, "").id;
    assert_eq!(
        r.out,
        format!(
            "✓ Created network hub\n  lobby → 172.16.1.1:25565  {lobby}\n  games → 172.16.1.2:25565  {games}\n"
        )
    );
    let r = d.run(&["network", "ls"]);
    assert_eq!(
        r.out
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["NAME", "PROXIES", "BACKENDS"]
    );
    assert!(
        r.out
            .contains("lobby → 172.16.1.1:25565, games → 172.16.1.2:25565"),
        "{}",
        r.out
    );
    assert!(d.run(&["-v", "network", "ls"]).out.starts_with("ID "));
    let id = d.run(&["-q", "network", "ls"]).out.trim().to_owned();
    assert!(id.starts_with("net_"), "{id}");
    let r = d.run(&["network", "inspect", "hub"]);
    assert!(r.out.starts_with(&format!("hub {id}\n")), "{}", r.out);
    let proxy = fake::instance(1, None, "").id;
    assert!(
        r.out.contains(&format!("  proxy    {proxy}  proxy  slot 0\n")),
        "{}",
        r.out
    );
    assert!(
        r.out
            .contains(&format!("  backend  {lobby}  lobby → 172.16.1.1:25565  slot 1\n")),
        "{}",
        r.out
    );
    let j = d.run(&["--json", "network", "inspect", &id]).json();
    assert_eq!(j["members"][2]["address"], "172.16.1.2:25565");
    // Killed: its member stays, without a slot (its rules are down).
    assert_eq!(d.run(&["kill", "games"]).code, 0);
    assert!(
        d.run(&["network", "inspect", "hub"])
            .out
            .contains("172.16.1.2:25565  –\n")
    );
    // Refusals: a taken name, an instance already in a network, a bad --backend.
    let r = d.run(&[
        "--json",
        "network",
        "create",
        "hub",
        "--proxy",
        "velocity",
        "--backend",
        "l=lobby",
    ]);
    assert_eq!(r.error().error.code, ErrorCode::NameConflict);
    let r = d.run(&[
        "--json",
        "network",
        "create",
        "two",
        "--proxy",
        "velocity",
        "--backend",
        "l=lobby",
    ]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InUse));
    assert_eq!(
        d.run(&["network", "create", "x", "--proxy", "a", "--backend", "lobby"])
            .code,
        2
    );
    assert_eq!(d.run(&["network", "create", "x", "--backend", "l=a"]).code, 2);
    let r = d.run(&[
        "--json",
        "network",
        "create",
        "x",
        "--proxy",
        "nope",
        "--backend",
        "l=lobby",
    ]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    let r = d.run(&[
        "--json",
        "-q",
        "network",
        "create",
        "solo",
        "--proxy",
        "velocity",
        "--backend",
        "l=lobby",
    ]);
    assert_eq!(r.code, 2, "both in hub already: {}", r.out);

    assert_eq!(d.run(&["network", "rm", "hub"]).out, "✓ Removed network hub\n");
    let r = d.run(&[
        "-q",
        "network",
        "create",
        "hub2",
        "--proxy",
        "velocity",
        "--backend",
        "l=lobby",
    ]);
    assert!(r.out.trim().starts_with("net_"), "{}", r.out);
    assert_eq!(
        d.run(&["--json", "network", "ls"])
            .json()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let r = d.run(&["--json", "network", "rm", "hub2"]);
    assert_eq!(r.json()["name"], "hub2");
    assert_eq!(d.run(&["-q", "network", "rm", "hub2"]).code, 5);
    let r = d.run(&[
        "--json",
        "network",
        "create",
        "hub3",
        "--proxy",
        "velocity",
        "--backend",
        "l=lobby",
    ]);
    assert_eq!(r.json()["name"], "hub3");
    assert_eq!(d.run(&["-q", "network", "rm", "hub3"]).out, "");
    assert!(d.calls().contains(&"create_network hub".to_owned()));
}

#[test]
fn network_alias_bad_backends_missing_and_ambiguous_networks() {
    let d = Daemon::start();
    // `networks` is the plural alias, like `snapshots` and `volumes`.
    let r = d.run(&["networks", "ls"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.starts_with("No networks."), "{}", r.out);
    // A backend needs both sides of SERVICE=INSTANCE (usage error, exit 2).
    for bad in ["=lobby", "lobby=", "="] {
        let r = d.run(&["network", "create", "x", "--proxy", "p", "--backend", bad]);
        assert_eq!(r.code, 2, "{bad}");
        assert!(r.err.contains("expected SERVICE=INSTANCE"), "{bad}: {}", r.err);
    }
    // Missing: inspect and rm are not_found (exit 5).
    let r = d.run(&["--json", "network", "inspect", "nope"]);
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    // Two networks whose ids share a prefix: the prefix is ambiguous (invalid_argument, exit 2).
    for name in ["p1", "b1", "p2", "b2"] {
        assert_eq!(d.run(&["spawn", "lp-demo", "--name", name]).code, 0);
    }
    for (n, p, b) in [("one", "p1", "b1"), ("two", "p2", "b2")] {
        let r = d.run(&[
            "network",
            "create",
            n,
            "--proxy",
            p,
            "--backend",
            &format!("s={b}"),
        ]);
        assert_eq!(r.code, 0, "{}", r.err);
    }
    let ids: Vec<String> = d
        .run(&["-q", "network", "ls"])
        .out
        .lines()
        .map(str::to_owned)
        .collect();
    let prefix = common_prefix(&ids[0], &ids[1]);
    assert!(prefix.len() >= "net_".len() + 4, "{ids:?}");
    let r = d.run(&["--json", "network", "inspect", prefix]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    assert!(r.error().error.message.contains("is ambiguous"));
}

#[test]
fn network_members_may_be_asleep_or_stopped_volume_backed_instances() {
    let d = Daemon::start();
    assert_eq!(d.run(&["spawn", "lp-demo", "--name", "proxy"]).code, 0);
    assert_eq!(
        d.run(&["spawn", "lp-demo", "--volume", "w", "--name", "smp"])
            .code,
        0
    );
    assert_eq!(d.run(&["hibernate", "smp"]).code, 0);
    let r = d.run(&[
        "--json",
        "network",
        "create",
        "hub",
        "--proxy",
        "proxy",
        "--backend",
        "lobby=smp",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    // Asleep: a member without a slot until its wake.
    assert_eq!(r.json()["members"][1]["slot"], Value::Null);
    // Stopped and volume-backed: a member too. Exited without a volume: not running.
    let mut stopped = fake::instance(7, Some("cold".into()), SNAPSHOT_ID);
    stopped.state = InstanceState::Stopped;
    stopped.volume = Some("vol_01JQA00000000000000000000X".into());
    let mut failed = fake::instance(8, Some("dead".into()), SNAPSHOT_ID);
    failed.state = InstanceState::Failed;
    d.fake.state().exited.extend([stopped, failed]);
    assert_eq!(d.run(&["spawn", "lp-demo", "--name", "proxy2"]).code, 0);
    let create = |name: &str, backend: &str| {
        d.run(&[
            "--json",
            "network",
            "create",
            name,
            "--proxy",
            "proxy2",
            "--backend",
            &format!("lobby={backend}"),
        ])
    };
    let r = create("cold", "dead");
    assert_eq!((r.code, r.error().error.code), (5, ErrorCode::NotFound));
    let r = create("cold", "cold");
    assert_eq!(r.code, 0, "{}", r.err);
}

/// The longest common prefix of two ids, `net_` plus the ULID characters they share.
fn common_prefix<'a>(a: &'a str, b: &str) -> &'a str {
    let n = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    &a[..n]
}

#[test]
fn snapshots_push_pull_and_prune_remote() {
    let d = Daemon::start();
    let r = d.run(&["snapshots", "push", "lp-demo"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.starts_with("✓ Pushed lp-demo → "), "{}", r.out);
    assert_eq!(
        d.calls().last().unwrap(),
        "push_snapshot lp-demo drop_local=false"
    );
    let r = d.run(&["snapshots", "ls"]);
    assert!(r.out.contains(" hot/disk/remote "), "{}", r.out);
    let r = d.run(&["--json", "snapshots", "push", "lp-demo", "--drop-local"]);
    assert_eq!(r.json()["artifacts"]["mem"]["tiers"]["disk"], Value::Null);
    let r = d.run(&["snapshots", "ls"]);
    assert!(r.out.contains(" remote "), "{}", r.out);
    assert_eq!(d.run(&["-q", "snapshots", "push", "lp-demo"]).out, "");

    let r = d.run(&["snapshots", "pull", "snp_01JQB000000000000000000RMT"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.starts_with("✓ Pulled snp_01JQB000000000000000000RMT ← "),
        "{}",
        r.out
    );
    let r = d.run(&[
        "--json",
        "snapshots",
        "pull",
        "snp_01JQB000000000000000001RMT",
        "--chunks",
    ]);
    assert_eq!(r.json()["artifacts"]["mem"]["tiers"]["disk"]["state"], "ready");
    assert_eq!(
        d.calls().last().unwrap(),
        "pull_snapshot snp_01JQB000000000000000001RMT chunks=true"
    );
    let r = d.run(&["--json", "snapshots", "pull", "not-an-id"]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    // A public URL only with the operator vouching for its publisher.
    let url = format!(
        "https://cdn.example.com/x/snapshots/sha256-{}/snp_01JQB000000000000000002RMT",
        "ab".repeat(32)
    );
    let r = d.run(&["--json", "snapshots", "pull", &url]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    assert!(r.error().error.message.contains("--trust-publisher"), "{}", r.err);
    let r = d.run(&["--json", "snapshots", "pull", &url, "--trust-publisher"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.json()["artifacts"]["mem"]["tiers"]["remote"]["trusted"], true);
    assert_eq!(
        d.calls().last().unwrap(),
        &format!("pull_snapshot {url} chunks=false trust_publisher")
    );

    let r = d.run(&["snapshots", "prune", "--remote", "--dry-run"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .starts_with("Would remove 1 remote snapshot(s), 400 MiB; 1 kept\n"),
        "{}",
        r.out
    );
    assert_eq!(
        d.calls().last().unwrap(),
        r#"prune {"expired":true,"stale":true,"dry_run":true,"verify":false,"remote":true}"#
    );
    let r = d.run(&["--json", "snapshots", "prune", "--remote"]);
    assert_eq!(r.json()["kept"][0]["reason"], "leased");
    // Local-only flags don't go with --remote.
    assert_eq!(
        d.run(&["snapshots", "prune", "--remote", "--keep-last", "2"])
            .code,
        2
    );
    assert_eq!(d.run(&["snapshots", "prune", "--remote", "--verify"]).code, 2);
    assert_eq!(
        d.run(&["snapshots", "prune", "--remote", "--grace", "1m"]).code,
        2
    );

    // hibernate --push asks for the background upload.
    d.run(&["spawn", "lp-demo", "--volume", "w", "--name", "smp"]);
    let r = d.run(&["hibernate", "smp", "--push"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        d.calls()
            .contains(&"hibernate smp players=Refuse push".to_owned()),
        "{:?}",
        d.calls()
    );

    // A memory-only snapshot (no disk tier, nothing pushed yet) has nothing to upload.
    {
        let mut s = d.fake.state();
        let snap = &mut s.snapshots[0];
        let t = snap.manifest["artifacts"]["mem"]["tiers"]
            .as_object_mut()
            .unwrap();
        t.insert("disk".into(), Value::Null);
        t.remove("remote");
    }
    let r = d.run(&["--json", "snapshots", "push", "lp-demo"]);
    assert_eq!((r.code, r.error().error.code), (2, ErrorCode::InvalidArgument));
    assert!(
        r.error().error.message.contains("no ready disk tier"),
        "{}",
        r.err
    );

    // No object store: every remote command says how to configure one.
    d.fake.state().remote_unset = true;
    for args in [
        &["--json", "snapshots", "push", "lp-demo"][..],
        &["--json", "snapshots", "pull", "snp_01JQB000000000000000000RMT"],
        &["--json", "snapshots", "prune", "--remote"],
    ] {
        let r = d.run(args);
        assert_eq!(
            (r.code, r.error().error.code),
            (2, ErrorCode::InvalidArgument),
            "{args:?}"
        );
        assert!(r.error().error.message.contains("--remote-url"), "{args:?}");
    }
}
