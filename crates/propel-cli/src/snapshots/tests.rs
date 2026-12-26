use super::*;
use crate::ui::Style;

fn now() -> jiff::Timestamp {
    "2026-12-11T14:02:00Z".parse().unwrap()
}

#[test]
fn formatting_helpers() {
    assert_eq!(human_bytes(10), "10 B");
    assert_eq!(human_bytes(5 << 20), "5 MiB");
    assert_eq!(human_bytes(1536 << 20), "1.5 GiB");
    assert_eq!(
        ls_lines(&[], Style::PLAIN, false, now()),
        ["No snapshots. propel-engine build makes one."]
    );
    assert_eq!(server_label("paper 26.3 #273", false), "Paper 26.3");
    assert_eq!(server_label("paper 26.3 #273", true), "Paper 26.3 #273");
    assert_eq!(server_label("", false), "–");
}

#[test]
fn a_manifest_this_build_cant_read_lists_as_broken() {
    let mut s = propel_core::daemon::fake::snapshot();
    s.manifest.remove("artifacts");
    let r = Row::from_api(&s);
    assert_eq!(r.state, "broken");
    assert!(
        r.error.as_deref().unwrap().starts_with("unreadable manifest: "),
        "{:?}",
        r.error
    );
    let l = ls_lines(&[r], Style::PLAIN, false, now());
    assert!(
        l[1].contains(" broken ") && l[1].contains("unreadable manifest"),
        "{}",
        l[1]
    );
}

#[test]
fn rows_take_eligibility_and_the_hot_state_from_the_daemon() {
    let mut s = propel_core::daemon::fake::snapshot();
    s.eligible = false;
    s.hot_state = Some("missing".into());
    s.ineligible_reasons = vec![propel_proto::api::IneligibleReason {
        field: "fingerprint.host_kernel.release".into(),
        kind: propel_proto::api::IneligibleKind::Mismatch,
        snapshot: None,
        host: None,
    }];
    let r = Row::from_api(&s);
    assert_eq!((r.eligible, r.hot), (false, HotState::Missing));
    assert_eq!(r.ineligible, ["fingerprint.host_kernel.release"]);
    let l = ls_lines(std::slice::from_ref(&r), Style::PLAIN, false, now());
    // Evicted but its disk tier is ready: it restores from disk; stale on this host.
    assert!(
        l[1].contains(" disk ") && l[1].ends_with("stale (fingerprint.host_kernel.release)"),
        "{}",
        l[1]
    );
    s.hot_state = None;
    assert_eq!(Row::from_api(&s).hot, HotState::None);
    s.hot_state = Some("bogus".into());
    assert_eq!(Row::from_api(&s).hot, HotState::None);
}

#[test]
fn inspect_lists_why_a_snapshot_is_ineligible() {
    let mut s = propel_core::daemon::fake::snapshot();
    s.eligible = false;
    s.ineligible_reasons = vec![propel_proto::api::IneligibleReason {
        field: "fingerprint.host_kernel.release".into(),
        kind: propel_proto::api::IneligibleKind::Mismatch,
        snapshot: Some("6.1".into()),
        host: Some("6.2".into()),
    }];
    let mut m: Snapshot<Manifest> = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
    let l = inspect_lines(&m, false);
    assert!(l[0].ends_with("ready, not eligible here"), "{}", l[0]);
    assert!(l.iter().any(|x| x == "  restored  never"), "{l:?}");
    m.last_restored_at = Some("2026-12-11T12:01:30Z".into());
    let l = inspect_lines(&m, false);
    assert!(l.iter().any(|x| x == "  restored  2026-12-11T12:01:30Z"), "{l:?}");
    assert!(
        l.iter()
            .any(|x| x == "  ✗ fingerprint.host_kernel.release (Mismatch): snapshot \"6.1\", host \"6.2\""),
        "{l:?}"
    );
}

#[test]
fn a_snapshot_whose_memory_is_lost_is_shown_as_that() {
    let mut s = propel_core::daemon::fake::snapshot();
    s.eligible = false;
    s.hot_state = Some("missing".into());
    s.ineligible_reasons = vec![propel_proto::api::IneligibleReason {
        field: "artifacts.mem.tiers".into(),
        kind: propel_proto::api::IneligibleKind::MemoryLost,
        snapshot: None,
        host: None,
    }];
    let l = ls_lines(&[Row::from_api(&s)], Style::PLAIN, false, now());
    assert!(
        l[1].contains(" lost ") && l[1].ends_with("was only in RAM"),
        "{}",
        l[1]
    );
    let m: Snapshot<Manifest> = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
    let l = inspect_lines(&m, false).join("\n");
    assert!(
        l.contains("lost: it was only in RAM when the machine went off"),
        "{l}"
    );
    assert!(!l.contains("snapshots warm") && !l.contains("  disk "), "{l}");
}

#[test]
fn prune_and_warm_lines() {
    let r = PruneReport {
        dry_run: true,
        removed: vec![],
        freed_bytes: 0,
        kept: vec![],
        warnings: vec!["left x alone".into()],
    };
    assert_eq!(
        prune_lines(&r),
        [
            "Would remove 0 item(s), 0 B; 0 snapshot(s) kept",
            "  warning: left x alone"
        ]
    );
    let w: WarmReport = serde_json::from_value(serde_json::json!({
        "id": "snp_x", "rehydrated": false,
        "hot": {"kind": "tmpfs", "path": "/run/propel/shm/hot/snp_x.mem"},
        "verified_chunks": 0, "timings_ms": {}
    }))
    .unwrap();
    assert_eq!(
        warm_line("x", &w, Style::PLAIN, false),
        "✓ x  already hot  0 chunks verified · tmpfs"
    );
    assert_eq!(
        warm_line("x", &w, Style::PLAIN, true),
        "✓ x  already hot  0 chunks verified · tmpfs /run/propel/shm/hot/snp_x.mem"
    );
    let small = WarmReport {
        rehydrated: true,
        hot_reason: Some("the host could make only 1776 of 2112 2 MiB pages".into()),
        ..w
    };
    assert_eq!(
        warm_line("x", &small, Style::PLAIN, false),
        "✓ x  warmed  0 chunks verified · tmpfs\n  \
         in 4 KiB pages, which is slower: the host could make only 1776 of 2112 2 MiB pages"
    );
}

#[test]
fn the_table_shows_tiers_sizes_and_expiry_in_80_columns() {
    let base = Row::from_api(&propel_core::daemon::fake::snapshot());
    let p = Style::PLAIN;
    let l = ls_lines(std::slice::from_ref(&base), p, false, now());
    assert_eq!(l[0], "NAME     SERVER      TIER      SIZE     RESTORED  EXPIRES");
    assert_eq!(l[1], "lp-demo  Paper 26.3  hot/disk  522 MiB  –         5d");
    assert!(l.iter().all(|x| x.chars().count() <= 80));
    // Restored two hours ago (and a clock ahead of this one's: no age).
    let mut r = base.clone();
    r.last_restored_at = Some("2026-12-11T12:01:30Z".parse().unwrap());
    let l = ls_lines(std::slice::from_ref(&r), p, false, now());
    assert_eq!(l[1], "lp-demo  Paper 26.3  hot/disk  522 MiB  2h ago    5d");
    assert!(ls_lines(std::slice::from_ref(&r), p, true, now())[1].contains("  2026-12-11 12:01  "));
    r.last_restored_at = Some("2026-12-11T15:00:00Z".parse().unwrap());
    let l = ls_lines(&[r], p, false, now());
    assert!(l[1].ends_with("  2026-12-11 15:00  5d"), "{}", l[1]);
    // Every tier.
    let mut r = base.clone();
    r.disk = None;
    r.disk_bytes = None;
    assert_eq!(tier(&r), ("hot".into(), Paint::Ok));
    assert!(
        ls_lines(std::slice::from_ref(&r), p, false, now())[1].contains(" 2.0 GiB "),
        "memory size without a disk tier"
    );
    r.hot = HotState::Missing;
    assert_eq!(tier(&r).0, "evicted");
    r.hot = HotState::None;
    r.memory_mib = 0;
    assert!(ls_lines(&[r], p, false, now())[1].contains(" –  "));
    // Expired, and unnamed (its short id).
    let mut r = base.clone();
    r.expires_at = "2026-12-01T00:00:00Z".parse().unwrap();
    r.name = None;
    let l = ls_lines(&[r], p, false, now());
    assert!(
        l[1].starts_with("snp_01JF7Q3XKZ8T  ") && l[1].ends_with("expired"),
        "{}",
        l[1]
    );
    // Verbose: the full id, memory and the timestamp.
    let v = ls_lines(std::slice::from_ref(&base), p, true, now());
    assert_eq!(
        v[0],
        "ID                              NAME     SERVER           TIER      SIZE     MEM    RESTORED  EXPIRES"
    );
    assert!(v[1].ends_with("2048M  –         2026-12-16 14:02"), "{}", v[1]);
    assert!(v[1].contains("Paper 26.3 #273"), "{}", v[1]);
    let mut unnamed = base;
    unnamed.name = None;
    assert!(ls_lines(&[unnamed], p, true, now())[1].contains("  –  "));
    // Colour: tiers and names painted.
    let c = ls_lines(
        &[Row::from_api(&propel_core::daemon::fake::snapshot())],
        Style { color: true },
        false,
        now(),
    );
    assert!(c[1].contains("\x1b[1;32mhot/disk\x1b[0m"), "{}", c[1]);
    assert!(c[1].starts_with("\x1b[1;97mlp-demo\x1b[0m"), "{}", c[1]);
}

#[test]
fn a_copy_on_disk_that_failed_is_shown_with_its_reason() {
    let mut s = propel_core::daemon::fake::snapshot();
    let disk = &mut s.manifest["artifacts"]["mem"]["tiers"]["disk"];
    disk["state"] = "failed".into();
    disk["error"] = "write /s/mem.chunks: No space left on device (os error 28)".into();
    let r = Row::from_api(&s);
    assert_eq!(tier(&r), ("hot (disk failed)".into(), Paint::Warn));
    let l = ls_lines(std::slice::from_ref(&r), Style::PLAIN, false, now());
    assert_eq!(l.len(), 3, "{l:?}");
    assert!(l[1].contains(" 2.0 GiB "), "what it takes in RAM: {}", l[1]);
    assert_eq!(
        l[2],
        format!(
            "! lp-demo: No space left on device. Its copy on disk couldn't be written{}. Free some space if the \
             disk is full; `propel-engine snapshots prune` tries again",
            lost_when(None, cfg!(windows))
        )
    );
    let l = ls_lines(std::slice::from_ref(&r), Style::PLAIN, true, now());
    assert!(
        l[2].contains("lp-demo: write /s/mem.chunks: No space left on device"),
        "{}",
        l[2]
    );
    assert!(lost_when(Some(&HotKind::Tmpfs), false).ends_with("when the machine goes off"));
    assert!(lost_when(Some(&HotKind::Tmpfs), true).contains("when the `propel` distro stops"));
    // A Mac's are in the store as they are.
    let on_disk = Row {
        hot_kind: Some(HotKind::Disk),
        ..r
    };
    assert!(!ls_lines(&[on_disk], Style::PLAIN, false, now())[2].contains("lost"));
    let s: Snapshot<Manifest> = parse(serde_json::to_value(&s).unwrap()).unwrap();
    let i = inspect_lines(&s, false);
    assert!(
        i.contains(&"  disk      failed · No space left on device".to_owned()),
        "{i:?}"
    );
}

fn with_remote(public: bool) -> Snapshot {
    let mut s = propel_core::daemon::fake::snapshot();
    let id = s.manifest["id"].as_str().unwrap().to_owned();
    s.manifest["artifacts"]["mem"]["tiers"]["remote"] = propel_core::daemon::fake::remote_tier(&id, public);
    s
}

#[test]
fn the_tier_column_shows_a_remote_tier() {
    let mut s = with_remote(false);
    s.hot_state = Some("present".into());
    assert_eq!(tier(&Row::from_api(&s)).0, "hot/disk/remote");
    // Only remote: restores page it in, so it is restorable (plain), not evicted.
    s.manifest["artifacts"]["mem"]["tiers"]["hot"] = Value::Null;
    s.manifest["artifacts"]["mem"]["tiers"]["disk"] = Value::Null;
    s.hot_state = Some("none".into());
    assert_eq!(tier(&Row::from_api(&s)), ("remote".into(), Paint::Plain));
    // A pending upload isn't a tier yet.
    s.manifest["artifacts"]["mem"]["tiers"]["remote"]["state"] = "pending".into();
    assert_eq!(tier(&Row::from_api(&s)), ("evicted".into(), Paint::Warn));
}

#[test]
fn push_pull_and_remote_prune_lines() {
    let s = with_remote(false);
    let l = remote_line("Pushed", &s, Style::PLAIN).unwrap();
    assert!(l.starts_with("✓ Pushed lp-demo → https://"), "{l}");
    assert!(l.ends_with("(381 MiB)"), "{l}");
    let mut p = with_remote(true);
    p.manifest["name"] = Value::Null;
    p.eligible = false;
    p.ineligible_reasons = vec![propel_proto::api::IneligibleReason {
        field: "fingerprint.host_kernel.release".into(),
        kind: propel_proto::api::IneligibleKind::Mismatch,
        snapshot: None,
        host: None,
    }];
    let l = remote_line("Pulled", &p, Style::PLAIN).unwrap();
    assert!(l.starts_with("✓ Pulled snp_") && l.contains(" ← "), "{l}");
    assert!(
        l.ends_with("; not eligible here (fingerprint.host_kernel.release)"),
        "{l}"
    );
    // No remote tier recorded: no line (the JSON still says what happened).
    assert_eq!(
        remote_line("Pushed", &propel_core::daemon::fake::snapshot(), Style::PLAIN),
        None
    );

    let m: Snapshot<Manifest> = serde_json::from_value(serde_json::to_value(&p).unwrap()).unwrap();
    let i = inspect_lines(&m, false);
    assert!(
        i.iter()
            .any(|x| x.starts_with("  remote    ready · 381 MiB at https://") && x.ends_with(" (public)")),
        "{i:?}"
    );

    let r = RemotePruneResponse {
        dry_run: true,
        removed: vec![RemotePruned {
            id: "snp_a".into(),
            key: "sha256-ab/snp_a".into(),
            reason: "expired".into(),
            bytes: 2 << 20,
            detail: None,
        }],
        kept: vec![RemotePruned {
            id: "snp_b".into(),
            key: "sha256-ab/snp_b".into(),
            reason: "leased".into(),
            bytes: 1 << 20,
            detail: Some("by h_1".into()),
        }],
        freed_bytes: 2 << 20,
    };
    assert_eq!(
        remote_prune_lines(&r),
        [
            "Would remove 1 remote snapshot(s), 2 MiB; 1 kept",
            "  expired      sha256-ab/snp_a (2 MiB)",
            "  kept: leased       sha256-ab/snp_b (1 MiB): by h_1",
        ]
    );
}

#[test]
fn how_the_plugins_got_into_a_snapshot() {
    let mut m: Manifest = serde_json::from_value(serde_json::Value::Object(
        propel_core::daemon::fake::snapshot().manifest,
    ))
    .unwrap();
    let mut lines = |how: serde_json::Value| {
        m.extra.insert(layers::LAYERING.into(), how);
        layers_lines(&m)
    };
    let nothing: [&str; 0] = [];
    assert_eq!(lines(Value::Null), nothing);
    assert_eq!(lines(serde_json::json!({"used": false})), nothing);
    let mut line = |how| lines(how).concat();
    let base = "snp_01JD3X8QZJ4M5N6P7R8S9TVWXY";
    let short = crate::instances::short_id(base);
    let late = serde_json::json!({"used": true, "base": base, "late": ["A", "B"]});
    assert_eq!(line(late), format!("A, B loaded into base {short}"));
    let none = serde_json::json!({"used": true, "base": base});
    assert_eq!(line(none), format!("those of base {short}"));
    let whole = serde_json::json!({"used": false, "reason": "no_base", "detail": "there is no base yet"});
    assert_eq!(line(whole), "all started with the server: there is no base yet");
    let late =
        serde_json::json!({"used": true, "base": base, "late": ["A"], "problems": ["[A] no", "A is late"]});
    let said = [&format!("A loaded into base {short}"), "[A] no", "A is late"];
    assert_eq!(lines(late.clone()), said);
    let mut s = propel_core::daemon::fake::snapshot();
    s.manifest.insert(layers::LAYERING.into(), late);
    let join = serde_json::json!({"problem": "nobody could"});
    s.manifest.insert("warmup_join".into(), join);
    let m: Snapshot<Manifest> = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
    let v = inspect_lines(&m, false);
    assert!(v.contains(&"            A is late".into()), "{v:?}");
    assert!(v.contains(&"  join      nobody could".into()), "{v:?}");

    let mut s = propel_core::daemon::fake::snapshot();
    s.manifest.insert("name".into(), Value::Null);
    let base = layers::BaseOf {
        server: propel_core::digest::Digest([1; 32]),
        with: vec![],
        without: vec!["A".into(), "B".into()],
        at_ready: false,
        log_ready: 0,
        shared: Vec::new(),
    };
    s.manifest.extend(base.mark());
    let r = Row::from_api(&s);
    let ls = |verbose| ls_lines(std::slice::from_ref(&r), Style::PLAIN, verbose, now())[1].clone();
    assert!(ls(false).starts_with(&format!("{} (base)  ", crate::instances::short_id(&r.id))));
    assert!(ls(true).starts_with(&format!("{}  (base)  ", r.id)));
    let m: Snapshot<Manifest> = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
    assert!(inspect_lines(&m, false).contains(&"  plugins   a base for builds, without A, B".into()));
}
