use super::*;
use crate::eligibility::HostFacts;
use crate::manifest::HotKind;
use propel_proto::ErrorCode;

fn host_for(m: &Manifest) -> HostFacts {
    let f = &m.fingerprint;
    HostFacts {
        vmm: f.vmm.clone(),
        host_kernel: f.host_kernel.clone(),
        cpu_fingerprint: f.cpu_fingerprint,
        arch: crate::manifest::Arch::X86_64,
        assets_hash: f.assets_hash,
    }
}

#[test]
fn a_recipe_comes_as_toml_text_or_as_the_clis_json() {
    let text = crate::recipe::tests::spec_example();
    let from_text = recipe(&Value::String(text.clone()), Some("propel.toml")).unwrap();
    // What the CLI sends: the parsed recipe as JSON. It round-trips exactly.
    let json = serde_json::to_value(&from_text).unwrap();
    assert_eq!(recipe(&json, None).unwrap(), from_text);
    // Shorthand, as text.
    let short = recipe(&json!("[server]\ntype = \"paper@26.3\"\neula = true\n"), None).unwrap();
    assert_eq!(short.server.version(), Some("26.3"));

    let e = recipe(&json!({"server": {"surprise": 1}}), Some("x.toml")).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RecipeInvalid);
    assert!(e.to_string().contains("recipe:"), "{e}");
    let e = recipe(&json!(3), None).unwrap_err();
    assert!(e.to_string().contains("expected a propel.toml text"), "{e}");
    // Checked for a build: the EULA must be accepted.
    let no_eula = text.replace("eula    = true", "eula    = false");
    assert_ne!(no_eula, text, "the example accepts the EULA");
    let e = recipe(&Value::String(no_eula), None).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RecipeInvalid);
}

#[test]
fn a_recipes_dev_table_is_ignored_as_toml_text() {
    let text = crate::recipe::tests::spec_example();
    let with = format!("{text}\n{}", crate::recipe::tests::DEV);
    assert_eq!(
        recipe(&json!(with), None).unwrap(),
        recipe(&json!(text), None).unwrap()
    );
    // Whoever sends JSON has parsed the file already: there it is an unknown key like any other.
    let mut json = serde_json::to_value(recipe(&json!(text), None).unwrap()).unwrap();
    json["dev"] = json!({});
    let e = recipe(&json, None).unwrap_err();
    assert!(e.to_string().contains("unknown field `dev`"), "{e}");
}

#[test]
fn a_lock_comes_as_toml_text_or_json() {
    assert_eq!(lock(None).unwrap(), None);
    assert_eq!(lock(Some(&Value::Null)).unwrap(), None);
    let l = Lock {
        version: 1,
        recipe_hash: crate::digest::Digest([7; 32]),
        server: crate::lock::LockedServer::managed(
            crate::recipe::ServerType::Paper,
            "26.3",
            Some(273),
            "https://example.invalid/paper.jar",
            crate::digest::Sha256Hex([1; 32]),
        ),
        plugins: vec![],
        mods: Vec::new(),
        secret: None,
        files: vec![],
        world: None,
    };
    assert_eq!(lock(Some(&json!(l.to_toml()))).unwrap(), Some(l.clone()));
    assert_eq!(lock(Some(&serde_json::to_value(&l).unwrap())).unwrap(), Some(l));
    let e = lock(Some(&json!({"version": "x"}))).unwrap_err();
    assert!(e.to_string().contains("lock:"), "{e}");
    let e = lock(Some(&json!([]))).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(lock(Some(&json!("not = [toml"))).is_err());
}

#[test]
fn snapshots_are_served_with_eligibility_hot_state_size_and_last_restore() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let mut m = crate::manifest::tests::sample_in(&store);
    m.artifacts.mem.bytes = 4096;
    let hot = store.hot_path(&HotKind::Tmpfs, &m.id);
    std::fs::create_dir_all(hot.parent().unwrap()).unwrap();
    std::fs::write(&hot, vec![0; 4096]).unwrap();
    let h = m.artifacts.mem.tiers.hot.as_mut().unwrap();
    h.kind = HotKind::Tmpfs;
    h.path = hot.to_string_lossy().into_owned();
    std::fs::create_dir_all(store.snapshot_dir(&m.id)).unwrap();
    snapshots::write_manifest(&store, &m).unwrap();
    let host = host_for(&m);
    let now: Timestamp = "2026-12-10T00:00:00Z".parse().unwrap();

    let s = snapshot(&store, &m, &host, now);
    assert_eq!(s.manifest["id"], json!(m.id));
    assert_eq!(s.hot_state.as_deref(), Some("present"));
    assert!(s.bytes.unwrap() >= 4096);
    // Never restored: no `last_restored_at`, in the JSON either.
    assert_eq!(s.last_restored_at, None);
    assert!(
        serde_json::to_value(&s)
            .unwrap()
            .get("last_restored_at")
            .is_none()
    );
    snapshots::mark_restored(&store, &m.id);
    let at = snapshot(&store, &m, &host, now).last_restored_at.unwrap();
    assert_eq!(
        Some(at.parse::<Timestamp>().unwrap()),
        snapshots::last_restored(&store, &m.id)
    );
    // Images absent here: not eligible, with the reasons.
    assert!(!s.eligible && !s.ineligible_reasons.is_empty());

    // A broken neighbour is listed, never eligible.
    std::fs::create_dir_all(store.snapshot_dir("snp_01JQ7Z0000000000000000000B")).unwrap();
    let all = list(&store, &host, now, false).unwrap();
    assert_eq!(all.len(), 2);
    let b = all
        .iter()
        .find(|s| s.manifest["state"] == "broken")
        .expect("listed");
    assert_eq!(b.manifest["id"], "snp_01JQ7Z0000000000000000000B");
    assert_eq!(b.manifest["error"], "no manifest");
    assert!(!b.eligible);
    std::fs::remove_file(&hot).unwrap();
    assert_eq!(
        snapshot(&store, &m, &host, now).hot_state.as_deref(),
        Some("missing")
    );

    // One of Propel's own is there for who asks.
    m.extra.extend(crate::layers::tests::a_base(&["Mine"]).mark());
    snapshots::write_manifest(&store, &m).unwrap();
    assert_eq!(list(&store, &host, now, false).unwrap().len(), 1);
    assert_eq!(list(&store, &host, now, true).unwrap().len(), 2);
}
