use super::*;
use propel_proto::{ErrorBody, ErrorCode};

fn run(dir: &Path, _root: bool, args: &[&str]) -> (u8, String, String) {
    let r = crate::testkit::run_ctx(|| Ok(crate::Ctx::for_tests(dir)), args);
    (r.code, r.out, r.err)
}

const RECIPE: &str = "[server]\ntype = \"paper@26.3\"\neula = true\n";

#[test]
fn a_valid_recipe_needs_a_daemon() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("propel.toml"), RECIPE).unwrap();
    let p = d.path().to_str().unwrap();
    for args in [
        &["--json", "build", p][..],
        &[
            "--json",
            "build",
            "--recipe",
            p,
            "--store",
            "memory",
            "--force",
            "--max-age",
            "1d",
        ],
    ] {
        let (code, out, err) = run(d.path(), false, args);
        assert_eq!(code, 3, "{err}");
        assert!(out.is_empty());
        let body: ErrorBody = serde_json::from_str(err.trim()).unwrap();
        assert_eq!(body.error.code, ErrorCode::DaemonUnreachable);
    }
    // The positional and the flag are the same argument.
    let (code, _, err) = run(d.path(), false, &["build", p, "--recipe", p]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("cannot be used with"), "{err}");
}

#[test]
fn recipe_errors_come_first() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().to_str().unwrap();
    for (text, needle) in [
        ("[server]\ntype = \"paper@26.3\"\n", "eula"),
        ("[server]\ntype = \"paper@26.3\"\neula = false\n", "eula"),
        ("[server]\ntype = \"paper@26.3#x\"\neula = true\n", "26.3#x"),
    ] {
        std::fs::write(d.path().join("propel.toml"), text).unwrap();
        let (code, _, err) = run(d.path(), true, &["build", p]);
        assert_eq!(code, 2, "{text}: {err}");
        assert!(err.contains("recipe_invalid") && err.contains(needle), "{err}");
    }
    std::fs::write(d.path().join("propel.toml"), RECIPE).unwrap();
    let (code, _, err) = run(d.path(), true, &["build", p, "--name", "snp_x"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("snp_"), "{err}");
    // A corrupt lock is a recipe error naming propel.lock.
    std::fs::write(d.path().join(LOCK_FILE), "not = [valid").unwrap();
    let (code, _, err) = run(d.path(), true, &["build", p]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains(LOCK_FILE), "{err}");
}

#[cfg(unix)]
#[test]
fn locks_round_trip_and_keep_the_directory_owner() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join(LOCK_FILE);
    assert!(read_lock(&p).unwrap().is_none());
    let lock = Lock {
        version: propel_core::lock::LOCK_VERSION,
        recipe_hash: propel_core::digest::Digest([7; 32]),
        server: propel_core::lock::LockedServer::managed(
            propel_core::recipe::ServerType::Paper,
            "26.3",
            Some(273),
            "https://fill-data.papermc.io/v1/objects/x/paper-26.3-273.jar",
            propel_core::digest::Sha256Hex([1; 32]),
        ),
        plugins: vec![],
        mods: Vec::new(),
        secret: None,
        files: vec![],
        world: None,
    };
    assert_eq!(
        write_lock(&p, &lock).unwrap(),
        None,
        "no chown needed, no warning"
    );
    assert_eq!(read_lock(&p).unwrap(), Some(lock));
    use std::os::unix::fs::MetadataExt;
    let (dir, file) = (
        std::fs::metadata(d.path()).unwrap(),
        std::fs::metadata(&p).unwrap(),
    );
    assert_eq!((file.uid(), file.gid()), (dir.uid(), dir.gid()));
    // A directory as the lock path is an I/O error, not "no lock".
    std::fs::remove_file(&p).unwrap();
    std::fs::create_dir(&p).unwrap();
    assert!(read_lock(&p).is_err());
}

#[test]
fn the_summary_reads_well() {
    use crate::ui::Style;
    let golden = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../propel-core/tests/golden/manifest-v1.json"
    ))
    .unwrap();
    let mut m = Manifest::from_json(&golden).unwrap();
    let took = std::time::Duration::from_millis(36_200);
    let p = Style::PLAIN;
    let v = summary(&m, false, Some(Path::new("proj/propel.lock")), took, p, true);
    assert_eq!(v[0], "✓ lp-demo  snapshot ready  1.3 GiB  36.2s");
    assert_eq!(v[1], format!("  id {}", m.id));
    assert_eq!(v[2], "  bake 24.1 s  ·  boot→ready 14.7 s  ·  snapshot path –");
    assert!(
        v[3].starts_with("  memory 2048 MiB (1360 MiB non-zero)  ·  hot hugetlbfs /run/propel/hugetlbfs/"),
        "{}",
        v[3]
    );
    assert_eq!(v[4], "  disk tier ready · 522 MiB (propel.chunks/v1)");
    assert_eq!(v[5], "  wrote proj/propel.lock");
    // Terse by default: the one line, and the lock as typed (`./` dropped).
    let terse = summary(&m, false, Some(Path::new("./propel.lock")), took, p, false);
    assert_eq!(
        terse,
        ["✓ lp-demo  snapshot ready  1.3 GiB  36.2s", "  wrote propel.lock"]
    );
    // Colour: the mark and time green, the name bold.
    let c = summary(&m, false, None, took, Style { color: true }, false);
    assert_eq!(
        c[0],
        "\x1b[1;32m✓\x1b[0m \x1b[1;97mlp-demo\x1b[0m  snapshot ready  1.3 GiB  \x1b[1;32m36.2s\x1b[0m"
    );
    m.stats.remove("bake_ms");
    let with_disk = m.artifacts.mem.tiers.disk.take();
    m.artifacts.mem.tiers.hot = None;
    let v = summary(&m, false, None, took, p, true);
    assert!(v[2].starts_with("  bake cached"), "{}", v[2]);
    m.stats.insert("image_ms".into(), serde_json::json!(1500.0));
    let single = summary(&m, false, None, took, p, true);
    assert!(
        single[2].starts_with("  bake none (1.5 s single boot)  ·"),
        "{}",
        single[2]
    );
    m.stats.remove("image_ms");
    let mut layered = m.clone();
    layered.stats.insert("restore_ms".into(), serde_json::json!(40.0));
    layered
        .stats
        .insert("load_plugins_ms".into(), serde_json::json!(3100.0));
    layered.extra.insert(
        propel_core::layers::LAYERING.into(),
        serde_json::json!({"used": true, "base": "snp_1", "late": ["A"]}),
    );
    let l = summary(&layered, false, None, took, p, true);
    assert_eq!(
        l[2],
        "  base restored in 0.0 s  ·  plugins loaded in 3.1 s  ·  snapshot path –"
    );
    assert_eq!(l[3], "  plugins: A loaded into base snp_1");
    // Nothing was loaded: the recipe only lost a plugin.
    layered.stats.remove("load_plugins_ms");
    let l = summary(&layered, false, None, took, p, true);
    assert_eq!(l[2], "  base restored in 0.0 s  ·  snapshot path –");
    // What is worth knowing is there without `-v`, but not for a snapshot that was there before.
    let mut second = |how: serde_json::Value, cached| {
        layered.artifacts.mem.tiers.disk = with_disk.clone();
        layered.extra.insert(propel_core::layers::LAYERING.into(), how);
        summary(&layered, cached, None, took, p, false)
            .get(1)
            .cloned()
            .unwrap_or_default()
    };
    let mut late = serde_json::json!({"used": true, "base": "snp_1", "late": ["A"], "problems": ["[A] no"]});
    assert_eq!(second(late.clone(), false), "  late plugins: [A] no");
    assert_eq!(second(late.clone(), true), "");
    late["problems"] = serde_json::json!(["[A] no", "x", "y"]);
    let more = "  late plugins: [A] no (and 2 more: propel-engine snapshots inspect lp-demo)";
    assert_eq!(second(late.clone(), false), more);
    late["unwaited"] = serde_json::json!(["A"]);
    late["problems"] = serde_json::json!(["Nobody waited for A"]);
    let forced = "  late plugins: Nobody waited for A: `build --force` does";
    assert_eq!(second(late.clone(), false), forced);
    late["problems"] = serde_json::json!([]);
    assert_eq!(second(late, false), "");
    let whole =
        |reason: &str| serde_json::json!({"used": false, "reason": reason, "detail": "there is none"});
    assert_eq!(second(whole("no_base"), false), "  whole build: there is none");
    assert_eq!(second(whole("first_build"), false), "");
    let mut alone = m.clone();
    alone.artifacts.mem.tiers.disk = with_disk.clone();
    alone.extra.insert(
        "warmup_join".into(),
        serde_json::json!({"problem": "nobody could"}),
    );
    let told = "  nobody could";
    assert_eq!(summary(&alone, false, None, took, p, false)[1..], [told]);
    assert!(summary(&alone, false, None, took, p, true).contains(&told.to_owned()));
    assert_eq!(summary(&alone, true, None, took, p, false)[1..], [told]);
    assert!(v[3].ends_with("hot none"), "{}", v[3]);
    assert_eq!(v[4], "  disk tier none (--store memory: lost on reboot)");
    let terse = summary(&m, false, None, took, p, false);
    assert_eq!(terse[1], "  memory only (--store memory): lost on reboot");
    // Cached: up to date, no time; an unnamed snapshot shows its short id.
    m.name = None;
    let v = summary(&m, true, None, took, p, false);
    assert_eq!(v, [format!("✓ {}  up to date (cached)", &m.id[..16])]);
    let v = summary(&m, true, None, took, p, true);
    assert_eq!(v.len(), 4, "{v:?}");
}

fn args(argv: &[&str]) -> BuildArgs {
    use clap::Parser as _;
    match crate::cli::Cli::try_parse_from(
        std::iter::once("propel-engine")
            .chain(["build"])
            .chain(argv.iter().copied()),
    )
    .unwrap()
    .cmd
    {
        crate::cli::Cmd::Build(a) => a,
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_command_line_maps_onto_the_build_request() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("propel.toml"), RECIPE).unwrap();
    let dir = d.path().to_str().unwrap();
    let a = args(&[dir]);
    let l = load(&a).unwrap();
    let r = request(&a, &l, None).unwrap();
    // The recipe has no name: the directory's.
    let from_dir = d
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(propel_core::scaffold::name_from_dir);
    assert!(from_dir.is_some());
    assert_eq!(r.name, from_dir);
    assert_eq!(l.dir_name, from_dir);
    assert_eq!(r.store, Store::Disk);
    assert!(!r.force && !r.locked && r.lock.is_none() && r.inputs.is_none());
    assert_eq!(r.max_age_s, None);
    // No wait: refused at once, and the field left out (an older daemon refuses unknown ones).
    assert_eq!(r.wait_capacity_ms, 0);
    assert!(
        serde_json::to_value(&r)
            .unwrap()
            .get("wait_capacity_ms")
            .is_none()
    );
    assert_eq!(
        r.origin.as_deref(),
        Some(d.path().join("propel.toml").to_str().unwrap())
    );
    // The recipe goes as JSON with the shorthand expanded, so the daemon reads it as written.
    let back: Recipe = serde_json::from_value(r.recipe.clone()).unwrap();
    assert_eq!(back, l.recipe);
    assert_eq!(r.recipe["server"]["type"], "paper@26.3");
    // An older daemon refuses unknown keys.
    assert!(r.recipe["snapshot"].get("layers").is_none());

    let a = args(&[
        dir,
        "--name",
        "lp",
        "--store",
        "memory",
        "--force",
        "--locked",
        "--max-age",
        "90m",
        "--wait-capacity",
        "2m",
        "--no-layers",
    ]);
    let mut l = load(&a).unwrap();
    l.lock = Some(propel_core::daemon::fake::lock());
    let inputs = UploadedInputs {
        world: Some("ab".repeat(32)),
        ..UploadedInputs::default()
    };
    let r = request(&a, &l, Some(inputs.clone())).unwrap();
    assert_eq!(r.name.as_deref(), Some("lp"));
    assert_eq!(r.store, Store::Memory);
    assert_eq!(r.recipe["snapshot"]["layers"], false);
    assert!(r.force && r.locked);
    assert_eq!(r.max_age_s, Some(5400));
    assert_eq!(r.wait_capacity_ms, 120_000);
    assert_eq!(serde_json::to_value(&r).unwrap()["wait_capacity_ms"], 120_000);
    assert_eq!(
        r.lock,
        Some(serde_json::to_value(propel_core::daemon::fake::lock()).unwrap())
    );
    assert_eq!(r.inputs, Some(inputs));
}
