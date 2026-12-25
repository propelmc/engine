use super::*;
use crate::cli::{Host, HttpListen, parse_host, parse_http};
use propel_proto::{ErrorBody, ErrorCode, api::VersionInfo};
use serde_json::Value;

struct Run {
    code: u8,
    out: String,
    err: String,
}

/// `propel-engine ARGS` against a test machine of its own, never the one this runs on: `serve` would be a
/// daemon there, on its user's own Propel.
fn propel(args: &[&str]) -> Run {
    run_in(tempfile::tempdir().unwrap().path(), args)
}

/// `propel-engine ARGS` against a test machine under `d` ([`Ctx::for_tests`]).
fn run_in(d: &std::path::Path, args: &[&str]) -> Run {
    run_on(crate::ctx::Ctx::for_tests(d), args)
}

fn run_on(ctx: crate::ctx::Ctx, args: &[&str]) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_with(
        std::iter::once("propel-engine").chain(args.iter().copied()),
        || Ok(ctx),
        &mut out,
        &mut err,
    );
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn json_err(r: &Run) -> ErrorBody {
    serde_json::from_str(r.err.trim())
        .unwrap_or_else(|e| panic!("stderr is not an error body ({e}): {}", r.err))
}

fn pinned_agent_sha() -> String {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest/agent/SHA256");
    std::fs::read_to_string(p)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn version_json_reports_the_pinned_agent() {
    let r = propel(&["version", "--json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: VersionInfo = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v.agent_sha256, pinned_agent_sha());
    assert_eq!(v.api, 1);
    assert_eq!(v.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        v.guest_init_sha256,
        propel_core::embedded::GUEST_INIT_SHA256.map(str::to_owned)
    );
    let keys: Vec<String> = serde_json::from_str::<serde_json::Map<String, Value>>(r.out.trim())
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let payload = crate::wsl::Payload::embedded().sha256;
    assert_eq!(v.linux_x86_64_sha256.as_deref(), payload);
    assert_eq!(
        keys.len(),
        5 + usize::from(payload.is_some()) + usize::from(v.e2fsprogs.is_some()),
        "exactly {{version, build_id, agent_sha256, guest_init_sha256, api}} (+ linux_x86_64_sha256 when embedded, e2fsprogs on a Mac that has them): {keys:?}"
    );
    // Global flags work before the subcommand too.
    assert_eq!(propel(&["--json", "version"]).out, r.out);
}

#[test]
fn version_human_lists_every_digest() {
    let r = propel(&["version"]);
    assert_eq!(r.code, 0);
    assert!(
        r.out
            .starts_with(&format!("propel-engine {}\n", env!("CARGO_PKG_VERSION")))
    );
    assert!(r.out.contains(&pinned_agent_sha()));
    assert!(r.out.contains("api         v1"));
    if propel_core::embedded::GUEST_INIT_SHA256.is_none() {
        assert!(r.out.contains("guest-init  stub"));
    }
    use crate::ctx::Platform;
    let d = tempfile::tempdir().unwrap();
    let mac = crate::ctx::Ctx {
        platform: Platform::Mac,
        ..crate::ctx::Ctx::for_tests(d.path())
    };
    let on_a_mac = run_on(mac, &["version"]);
    assert!(on_a_mac.out.contains("\n  e2fsprogs   "), "{}", on_a_mac.out);
    assert!(!r.out.contains("e2fsprogs"), "{}", r.out);
    match (crate::wsl::Payload::embedded().sha256, cfg!(windows)) {
        (Some(s), _) => assert!(
            r.out
                .contains(&format!("  wsl-vm      {s} (linux-x86_64 daemon)"))
        ),
        (None, true) => assert!(r.out.contains("  wsl-vm      stub (dev build;"), "{}", r.out),
        (None, false) => assert!(!r.out.contains("wsl-vm"), "{}", r.out),
    }
    let ctx = crate::ctx::Ctx::from_env().unwrap();
    let os = match &ctx.platform {
        Platform::Mac => "macos",
        Platform::Linux => "linux",
        Platform::Wsl(b) => {
            assert_eq!(b.url(), "http://127.0.0.1:7171");
            assert_eq!(b.build_id, env!("PROPEL_BUILD_ID_RESOLVED"));
            "windows"
        }
    };
    assert_eq!(os, std::env::consts::OS);
}

#[test]
fn help_and_clap_version_exit_zero_and_list_every_command() {
    let r = propel(&["--help"]);
    assert_eq!(r.code, 0);
    for c in [
        "setup",
        "init",
        "doctor",
        "build",
        "spawn",
        "reset",
        "snap",
        "metadata",
        "ls",
        "exec",
        "logs",
        "ping",
        "kill",
        "snapshots",
        "serve",
        "vm",
        "connect",
        "uninstall",
        "version",
    ] {
        assert!(
            r.out.contains(&format!("  {c}")),
            "missing {c} in help:\n{}",
            r.out
        );
    }
    for g in ["--json", "--host", "--quiet", "--verbose"] {
        assert!(r.out.contains(g), "missing {g}");
    }
    // No plugin dispatch: the front door `propel` owns modules.
    assert!(r.out.starts_with("Instant"), "{}", r.out);
    assert!(
        r.out.contains("Usage: propel-engine [OPTIONS] <COMMAND>"),
        "{}",
        r.out
    );
    assert!(!r.out.contains("plugin"), "{}", r.out);
    let v = propel(&["--version"]);
    assert_eq!(
        (v.code, v.out.trim()),
        (0, format!("propel-engine {}", env!("CARGO_PKG_VERSION")).as_str())
    );
    assert_eq!(propel(&["snapshots", "--help"]).code, 0);
}

#[test]
fn no_subcommand_is_a_usage_error() {
    let r = propel(&[]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("Usage"), "{}", r.err);
    // Even with --json, the bare-invocation help goes to stderr as text.
    assert_eq!(propel(&["--json"]).code, 2);
}

#[test]
fn usage_errors_exit_2_and_render_json_bodies() {
    for args in [
        vec!["frobnicate"],
        vec!["exec", "ins_1", "--shell"],
        vec!["exec", "ins_1", "list", "--shell", "--", "ls"],
        vec!["exec", "ins_1", "--", "ls"],
        vec!["kill", "a", "--all"],
        vec!["-q", "-v", "version"],
        vec!["spawn", "s", "--timeout", "soon"],
        vec!["spawn", "s", "--count", "0"],
        vec!["spawn", "s", "--clock-offset", "1d1d"],
        vec!["build", "--store", "tape"],
        vec!["serve", "--memory-backing", "4k"],
        vec!["serve", "--http", "localhost"],
        vec!["--host", "tcp://x", "version"],
        vec!["ls", "--bogus"],
    ] {
        let r = propel(&args);
        assert_eq!(r.code, 2, "{args:?}: {}", r.err);
        // Up front: after `--` it would be part of an exec's argv.
        let mut j = args.clone();
        j.insert(0, "--json");
        let rj = propel(&j);
        assert_eq!(rj.code, 2, "{j:?}");
        let body = json_err(&rj);
        assert_eq!(body.error.code, ErrorCode::InvalidArgument, "{j:?}");
        assert!(!body.error.message.is_empty());
    }
}

#[test]
fn serve_checks_everything_before_it_starts() {
    // A ready runner's facts keep the backing guard independent of where the tests run (root on
    // a small box would fail the pool trial).
    let ready = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../propel-core/tests/golden/fake-probe/azure-hyperv-nested.json"
    );
    let serve = |root: bool, args: &[&str]| {
        let d = tempfile::tempdir().unwrap();
        let ctx = || {
            let mut c = Ctx::for_tests(d.path());
            c.fake_probe = Some(crate::ctx::load_fake_probe(Path::new(ready))?);
            c.is_root = root;
            Ok(c)
        };
        let argv: Vec<&str> = ["--json", "serve"]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        crate::testkit::run_ctx(ctx, &argv)
    };
    for args in [
        &[][..],
        &[
            "--http",
            "off",
            "--session",
            "--idle-exit",
            "10m",
            "--hugepages",
            "static",
            "--max-instances",
            "4",
            "--slots",
            "4",
            "--port-base",
            "30000",
        ],
        &["--http", "0.0.0.0:7171", "--http-allow-remote"],
    ] {
        let r = serve(false, args);
        assert_eq!(r.code, 8, "{args:?}: {}", r.err);
        let e = r.error().error;
        assert_eq!(e.code, ErrorCode::EnvUnsupported);
        assert!(e.message.contains("needs root"), "{}", e.message);
        assert!(r.err.contains("sudo systemctl start propel.socket"), "{}", r.err);
        // Root, but no runtime assets installed.
        let r = serve(true, args);
        assert_eq!(r.code, 8, "{args:?}: {}", r.err);
        assert!(
            r.err.contains("no runtime assets") && r.err.contains("sudo propel-engine setup"),
            "{}",
            r.err
        );
    }
    // Argument rules come first.
    assert_eq!(serve(true, &["--http", "0.0.0.0:7171"]).code, 2);
}

#[test]
fn serve_plans_its_listeners_and_host_summary() {
    use clap::Parser;
    let ready = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../propel-core/tests/golden/fake-probe/azure-hyperv-nested.json"
    );
    let d = tempfile::tempdir().unwrap();
    let mut ctx = Ctx::for_tests(d.path());
    ctx.fake_probe = Some(crate::ctx::load_fake_probe(Path::new(ready)).unwrap());
    let args = |argv: &[&str]| {
        let cli =
            Cli::try_parse_from(["propel-engine", "serve"].into_iter().chain(argv.iter().copied())).unwrap();
        let Cmd::Serve(a) = cli.cmd else { panic!() };
        a
    };
    let a = args(&["--listen", "unix:/tmp/p.sock", "--session", "--idle-exit", "90s"]);
    let l = crate::serve::listen_config(&ctx, &a, Some(990)).unwrap();
    assert_eq!(l.unix, PathBuf::from("/tmp/p.sock"));
    assert_eq!(l.http, Some("127.0.0.1:7171".parse().unwrap()));
    assert_eq!(l.token_path, d.path().join("home/api-token"));
    assert_eq!(
        (l.group, l.idle_exit, l.activation),
        (Some(990), Some(std::time::Duration::from_secs(90)), false)
    );
    // The instance cap: --max-instances, else min(--slots, 8) (spec §3.3).
    assert_eq!(crate::serve::max_instances(&args(&[])), 8);
    assert_eq!(crate::serve::max_instances(&args(&["--slots", "32"])), 8);
    assert_eq!(crate::serve::max_instances(&args(&["--slots", "3"])), 3);
    assert_eq!(
        crate::serve::max_instances(&args(&["--slots", "32", "--max-instances", "20"])),
        20
    );
    // How servers are counted: with what they are expected to need, or all.
    use propel_proto::api::RoomPolicy;
    assert_eq!(crate::serve::room(&args(&[])), RoomPolicy::Expected);
    assert_eq!(
        crate::serve::room(&args(&["--room", "expected"])),
        RoomPolicy::Expected
    );
    assert_eq!(crate::serve::room(&args(&["--room", "full"])), RoomPolicy::Full);
    // The object store: none unless --remote-url; credentials and region from the environment.
    let none = |_: &str| None;
    assert!(crate::serve::remote_config(&args(&[]), &none).unwrap().is_none());
    let env = |k: &str| match k {
        "PROPEL_REMOTE_ACCESS_KEY_ID" => Some("AKID".to_owned()),
        "PROPEL_REMOTE_SECRET_ACCESS_KEY" => Some("secret".to_owned()),
        "PROPEL_REMOTE_REGION" => Some("auto".to_owned()),
        _ => None,
    };
    let r = crate::serve::remote_config(&args(&["--remote-url", "https://s3.example.com/bkt/pre"]), &env)
        .unwrap()
        .unwrap();
    assert_eq!(
        (r.store_id().as_str(), r.prefix.as_str(), r.region.as_str()),
        ("https://s3.example.com/bkt", "pre", "auto")
    );
    assert!(r.credentials.is_some() && !format!("{r:?}").contains("secret"));
    let r = crate::serve::remote_config(
        &args(&[
            "--remote-url",
            "https://bkt.s3.example.com/pre",
            "--remote-addressing",
            "virtual",
            "--remote-region",
            "eu-west-1",
        ]),
        &none,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        (r.bucket, r.region.as_str(), r.credentials),
        (None, "eu-west-1", None)
    );
    let bad = |argv: &[&str]| {
        crate::serve::remote_config(&args(argv), &none)
            .unwrap_err()
            .code()
    };
    assert_eq!(
        bad(&["--remote-url", "https://h/b", "--remote-addressing", "sideways"]),
        ErrorCode::InvalidArgument
    );
    assert_eq!(bad(&["--remote-url", "ftp://h/b"]), ErrorCode::InvalidArgument);
    // The store's flags need --remote-url.
    assert!(Cli::try_parse_from(["propel-engine", "serve", "--remote-push-hibernate"]).is_err());
    let l = crate::serve::listen_config(&ctx, &args(&["--http", "off"]), None).unwrap();
    assert_eq!((l.http, l.activation, l.idle_exit), (None, true, None));
    assert_eq!(l.unix, ctx.run_dir.join("propel.sock"));
    let mut bad = args(&[]);
    bad.listen = Some(Host::Http("127.0.0.1:1".into()));
    assert_eq!(
        crate::serve::listen_config(&ctx, &bad, None).unwrap_err().code(),
        ErrorCode::InvalidArgument
    );

    let crate::ctx::HostSnapshot::Linux(f) = ctx.probe(crate::ctx::ProbeDepth::Quick) else {
        panic!()
    };
    let s = crate::serve::summary(&f);
    assert_eq!(s.env, propel_proto::api::EnvClass::HypervNested);
    assert_eq!(s.arch, f.arch.to_string());
    assert_eq!((s.kernel.as_str(), s.kvm), (f.kernel_release.as_str(), true));
    let d = crate::serve::decide(&ctx, &args(&["--memory-backing", "uffd"]))
        .unwrap()
        .backing;
    assert_eq!(d.mode, propel_proto::api::MemoryBacking::Uffd4k);
    assert_eq!(
        crate::serve::backing_request(crate::cli::MemoryBackingArg::File4k),
        propel_core::backing::BackingRequest::File4k
    );
}

/// A daemon in a 6 GiB Linux VM on an Apple M3, restarting with hot snapshots in `/run/propel/hugetlbfs`: the
/// daemon starts, and when they leave less than one instance's room it evicts the oldest whose
/// disk tier can re-warm it; a host short even counting them is still refused (exit 8).
#[test]
fn serve_counts_and_evicts_its_own_hot_snapshots_at_start() {
    let vm = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../propel-core/tests/golden/fake-probe/apple-vz-nested.json"
    );
    let golden = include_str!("../../propel-core/tests/golden/manifest-v1.json");
    let d = tempfile::tempdir().unwrap();
    let facts = |free: u64, hot: u64| {
        let crate::ctx::HostSnapshot::Linux(mut f) = crate::ctx::load_fake_probe(Path::new(vm)).unwrap()
        else {
            panic!()
        };
        f.hugetlb.propel_hot_pages = Some(hot);
        f.hugetlb.trial = Some(propel_core::probe::HugepageTrial {
            baseline: hot,
            surplus: 0,
            free_before: 0,
            requested: hot + 1088,
            granted: hot + free,
            free_after: free,
            restored: true,
            reclaimed: false,
        });
        crate::ctx::HostSnapshot::Linux(f)
    };
    let ctx = |free, hot, root| {
        let mut c = Ctx::for_tests(d.path());
        c.fake_probe = Some(facts(free, hot));
        c.is_root = root;
        c
    };
    let args = || {
        use clap::Parser;
        let Cmd::Serve(a) = Cli::try_parse_from(["propel-engine", "serve"]).unwrap().cmd else {
            panic!()
        };
        a
    };
    // The committed 2 GiB snapshot of the golden manifest, hot on "hugetlbfs" (a plain file).
    let store = ctx(0, 0, true).store();
    let mut m: propel_core::manifest::Manifest = serde_json::from_str(golden).unwrap();
    propel_core::remote::pull::confine_images(&store, &mut m).unwrap();
    let hot = store.hugetlb_hot(&m.id);
    m.artifacts.mem.tiers.hot.as_mut().unwrap().path = hot.to_string_lossy().into_owned();
    std::fs::create_dir_all(store.snapshot_dir(&m.id)).unwrap();
    std::fs::create_dir_all(store.hugetlbfs()).unwrap();
    std::fs::File::create(&hot)
        .unwrap()
        .set_len(m.artifacts.mem.bytes)
        .unwrap();
    propel_core::snapshots::write_manifest(&store, &m).unwrap();

    // The upgrade that failed: 1024 hot pages + 1111 free. Enough room: nothing evicted.
    let dec = crate::serve::decide(&ctx(1111, 1024, true), &args()).unwrap();
    assert_eq!(dec.backing.mode, propel_proto::api::MemoryBacking::Hugetlb2m);
    assert_eq!(crate::serve::headroom_short(&dec.facts), None);
    drop(dec);
    assert!(hot.exists());

    // Truly short: refused cleanly, the hot tier kept (evicting it would change nothing).
    let short = ctx(900, 1024, true);
    let crate::ctx::HostSnapshot::Linux(sf) = short.probe(crate::ctx::ProbeDepth::Backing) else {
        panic!()
    };
    assert_eq!(crate::serve::headroom_short(&sf), None);
    let e = crate::serve::decide(&short, &args()).err().unwrap();
    assert_eq!(e.exit_code(), 8);
    assert!(
        e.to_string().contains("plus 1024 held by Propel's hot snapshots"),
        "{e}"
    );
    assert!(hot.exists());

    // Two hot snapshots' worth and 500 free: the host passes, but no instance would fit.
    let tight = ctx(500, 2048, true);
    let crate::ctx::HostSnapshot::Linux(tf) = tight.probe(crate::ctx::ProbeDepth::Backing) else {
        panic!()
    };
    assert_eq!(crate::serve::headroom_short(&tf), Some((500, 1024)));
    let fits = ctx(1024, 2048, true);
    let crate::ctx::HostSnapshot::Linux(ff) = fits.probe(crate::ctx::ProbeDepth::Backing) else {
        panic!()
    };
    assert_eq!(crate::serve::headroom_short(&ff), None, "one more fits");
    // Not root: refused next anyway.
    let unprivileged = crate::serve::decide(&ctx(500, 2048, false), &args()).unwrap();
    assert!(unprivileged.lock.is_none() && hot.exists());
    // A daemon already running here, or on the host with other directories: nothing is touched.
    let in_use = || {
        let e = crate::serve::decide(&tight, &args()).err().unwrap();
        assert_eq!(e.code(), propel_proto::ErrorCode::InUse, "{e}");
        assert!(hot.exists());
        e.to_string()
    };
    let running = store.try_claim().unwrap().unwrap();
    in_use();
    drop(running);
    let other = Ctx {
        propel_home: d.path().join("home2"),
        run_dir: d.path().join("run2"),
        ..ctx(5000, 0, true)
    };
    let elsewhere = crate::serve::decide(&other, &args()).unwrap();
    let e = in_use();
    // (Nobody can read a file that is locked on Windows, where no daemon runs.)
    let named = e.contains(&format!("{} that listens on", other.propel_home.display()));
    assert!(named || cfg!(windows), "{e}");
    drop(elsewhere);
    let dec = crate::serve::decide(&tight, &args()).unwrap();
    assert_eq!(dec.backing.mode, propel_proto::api::MemoryBacking::Hugetlb2m);
    assert!(!hot.exists(), "evicted");
    let after = propel_core::snapshots::load(&store, &m.id).unwrap();
    assert_eq!(after.artifacts.mem.tiers.hot, None);
    assert!(
        propel_core::snapshots::disk_ready(&after),
        "re-warmed from its disk tier"
    );
    // Nothing left to evict: the decision stands on the probe.
    let lock = dec.lock.unwrap();
    assert!(crate::serve::make_headroom(&tight, &lock, 500, 1088).is_empty());
    // A store a prune holds: a warning, nothing evicted, the daemon still starts.
    let held = store.lock_exclusive().expect("the store lock");
    assert!(crate::serve::make_headroom(&tight, &lock, 500, 1088).is_empty());
    drop((held, lock));
    // `--memory-backing uffd` doesn't measure the pool: no eviction either.
    let backing = |b: &str| {
        use clap::Parser;
        let Cmd::Serve(a) = Cli::try_parse_from(["propel-engine", "serve", "--memory-backing", b])
            .unwrap()
            .cmd
        else {
            panic!()
        };
        a
    };
    assert!(
        crate::serve::decide(&tight, &backing("uffd")).is_err(),
        "uffd is refused on apple-vz-nested"
    );

    // A daemon that died left one on tmpfs, which servers on the pool can't map: with the pool asked for
    // it goes before the pool is tried, whatever that finds. `auto` hasn't decided yet and leaves it.
    use propel_core::manifest::HotKind;
    let small = store.hot_path(&HotKind::Tmpfs, &m.id);
    let mut left = after;
    left.artifacts.mem.tiers.hot = m.artifacts.mem.tiers.hot.clone().map(|mut h| {
        h.kind = HotKind::Tmpfs;
        h.path = small.to_string_lossy().into_owned();
        h
    });
    std::fs::create_dir_all(small.parent().unwrap()).unwrap();
    let file = std::fs::File::create(&small).unwrap();
    file.set_len(m.artifacts.mem.bytes).unwrap();
    drop(file);
    propel_core::snapshots::write_manifest(&store, &left).unwrap();
    assert!(crate::serve::decide(&short, &args()).is_err());
    assert!(small.exists());
    // All there is of its memory: it stays, and counts as what the pool would hold of it.
    let mut pending = left.clone();
    pending.artifacts.mem.tiers.disk = None;
    propel_core::snapshots::write_manifest(&store, &pending).unwrap();
    let dec = crate::serve::decide(&ctx(900, 200, true), &backing("hugetlb")).unwrap();
    assert!(
        dec.backing.reason.contains("plus 1224 held by Propel's"),
        "{}",
        dec.backing.reason
    );
    drop(dec);
    assert!(small.exists());
    propel_core::snapshots::write_manifest(&store, &left).unwrap();
    // So does what the daemon was dumping as it died, for either: nothing uses it.
    let dump = store.shm_staging("op_dead");
    std::fs::create_dir_all(&dump).unwrap();
    assert!(crate::serve::decide(&short, &backing("hugetlb")).is_err());
    assert!(!small.exists() && !dump.exists());
}

/// Where the daemon runs on the host itself, `propel-engine vm` explains itself. (On Windows:
/// vm/tests.rs.)
#[test]
fn vm_is_windows_only() {
    let d = tempfile::tempdir().unwrap();
    for sub in [
        &["vm", "start"][..],
        &["vm", "stop"],
        &["vm", "status"],
        &["vm", "shell"],
        &["vm", "destroy"],
        &["vm", "upgrade"],
        &["vm", "config", "--idle-timeout", "15m"],
    ] {
        let r = run_in(d.path(), sub);
        assert_eq!(r.code, 8, "{sub:?}");
        assert!(
            r.err.starts_with("error[env_unsupported]: `propel-engine vm`") && !r.err.contains("Lima"),
            "{}",
            r.err
        );
    }
    // Who used it for the VM of an earlier version on a Mac learns what has become of that. What deletes it
    // is said only to who wanted that, with what goes, and never as the remedy, which scripts follow.
    std::fs::create_dir_all(d.path().join("home/lima/propel-vm")).unwrap();
    for (sub, deletes) in [("stop", false), ("start", false), ("destroy", true)] {
        let r = run_in(d.path(), &["vm", sub, "--json"]);
        assert_eq!(r.code, 8);
        let e = json_err(&r).error;
        for says in [
            "still holds its worlds and snapshots",
            "`propel-engine doctor` says how",
        ] {
            assert!(e.message.contains(says), "{}", e.message);
        }
        let old = crate::mac::old_vm::OldVm::find(&d.path().join("home")).unwrap();
        let delete = format!(
            "This deletes it, with every world and snapshot in it: {}",
            old.delete
        );
        assert_eq!(e.message.ends_with(&delete), deletes, "{}", e.message);
        assert_eq!(
            r.err.matches("limactl").count(),
            if deletes { 2 } else { 0 },
            "{}",
            r.err
        );
    }
}

#[test]
fn a_volumes_size_takes_a_unit_or_none() {
    use clap::Parser;
    let size = |s: &str| {
        let argv = ["propel-engine", "volumes", "create", "snap", "--size", s];
        match Cli::try_parse_from(argv)?.cmd {
            Cmd::Volumes(crate::cli::VolumesCmd::Create { size, .. }) => Ok(size),
            other => panic!("{other:?}"),
        }
    };
    for (s, n) in [("11", 11), ("11GiB", 11), ("11gib", 11), ("11G", 11), (" 8g ", 8)] {
        assert_eq!(size(s).unwrap(), Some(n), "{s:?}");
    }
    for (s, why) in [
        ("0", "must be 1–1024 GiB"),
        ("1025", "must be 1–1024 GiB"),
        ("11MB", "expected GiB"),
        ("", "expected GiB"),
    ] {
        let e: clap::Error = size(s).unwrap_err();
        assert!(e.to_string().contains(why), "{s:?}: {e}");
    }
}

#[test]
fn serve_defaults_enable_loopback_http_and_validate_flags() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["propel-engine", "serve"]).unwrap();
    let Cmd::Serve(a) = cli.cmd else { panic!() };
    assert_eq!(a.listen, None, "the run directory's");
    assert_eq!(
        a.http,
        HttpListen::On("127.0.0.1:7171".parse().unwrap()),
        "HTTP on by default (spec §5.2)"
    );
    assert_eq!((a.slots, a.port_base), (8, 25600));
    a.validate().unwrap();

    for (args, needle) in [
        (&["serve", "--http", "0.0.0.0:7171"][..], "not loopback"),
        (
            &["serve", "--listen", "http://127.0.0.1:1"],
            "--listen takes unix:PATH",
        ),
        (
            &["serve", "--port-base", "65000", "--slots", "100"],
            "exceeds 65535",
        ),
        // Asleep instances' gateways need ports too.
        (&["serve", "--port-base", "64200"], "(8 slots + 64 asleep)"),
        (
            &["serve", "--max-instances", "9"],
            "--max-instances must be in 1..=8",
        ),
        (&["serve", "--max-instances", "0"], "--max-instances"),
    ] {
        let r = propel(args);
        assert_eq!(r.code, 2, "{args:?}");
        assert!(r.err.contains(needle), "{args:?}: {}", r.err);
    }
    let cli = Cli::try_parse_from(["propel-engine", "serve", "--http", "[::1]:7171"]).unwrap();
    let Cmd::Serve(a) = cli.cmd else { panic!() };
    a.validate().expect("IPv6 loopback is fine");
}

#[test]
fn hosts_parse_and_display() {
    assert_eq!(
        parse_host("unix:/run/propel/propel.sock").unwrap(),
        Host::Unix("/run/propel/propel.sock".into())
    );
    assert_eq!(
        parse_host("http://127.0.0.1:7171/").unwrap(),
        Host::Http("127.0.0.1:7171".into())
    );
    assert_eq!(
        parse_host("http://localhost:7171").unwrap().to_string(),
        "http://localhost:7171"
    );
    assert_eq!(parse_host("unix:/x").unwrap().to_string(), "unix:/x");
    for bad in [
        "unix:",
        "http://",
        "http://:1",
        "http://h",
        "http://h:0",
        "http://h:99999",
        "/run/x.sock",
        "https://h:1",
    ] {
        assert!(parse_host(bad).is_err(), "{bad}");
    }
    assert_eq!(parse_http("off").unwrap(), HttpListen::Off);
    assert!(parse_http("7171").is_err());
    // PROPEL_HOST is honoured (clap env) — checked through the parser directly.
    use clap::Parser;
    let cli = Cli::try_parse_from(["propel-engine", "--host", "unix:/tmp/a.sock", "version"]).unwrap();
    assert_eq!(cli.global.host, Some(Host::Unix("/tmp/a.sock".into())));
}

// ---- init ----------------------------------------------------------------------------------

#[test]
fn init_scaffolds_a_recipe_that_needs_the_eula() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("My Plugin");
    let r = propel(&["init", proj.to_str().unwrap()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("snapshot name \"my-plugin\""), "{}", r.out);
    assert!(r.out.contains("accept the Minecraft EULA"), "{}", r.out);
    assert!(
        r.out.ends_with(&format!(
            "next: cd {} && propel-engine build && propel-engine spawn\n",
            proj.display()
        )),
        "{}",
        r.out
    );
    assert_eq!(
        crate::init_next(std::path::Path::new(".")),
        "next: propel-engine build && propel-engine spawn"
    );
    let text = std::fs::read_to_string(proj.join("propel.toml")).unwrap();
    let recipe = Recipe::from_toml(&text, None).unwrap();
    assert_eq!(recipe.server.version(), Some("26.3"));
    assert_eq!(recipe.server.eula, Some(false), "never implied");
    assert!(!proj.join(".propel.toml.tmp").exists());

    // Building it refuses until the EULA is accepted.
    let b = propel(&["build", proj.to_str().unwrap()]);
    assert_eq!(b.code, 2, "{}", b.err);
    assert!(b.err.contains("server.eula: must be true"), "{}", b.err);
}

#[test]
fn init_json_accept_eula_and_overwrite_rules() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().to_str().unwrap();
    let r = propel(&[
        "init",
        p,
        "--accept-eula",
        "--name",
        "lp-demo",
        "--paper",
        "26.4",
        "--json",
    ]);
    assert_eq!(r.code, 0, "{}", r.err);
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["name"], "lp-demo");
    assert_eq!(v["paper"], "26.4");
    assert_eq!(v["eula_accepted"], true);
    assert_eq!(
        v["path"],
        Value::from(dir.path().join("propel.toml").to_str().unwrap())
    );
    let recipe = Recipe::from_toml(
        &std::fs::read_to_string(dir.path().join("propel.toml")).unwrap(),
        None,
    )
    .unwrap();
    recipe.validate_for_build(None).unwrap();

    let again = propel(&["init", p]);
    assert_eq!(again.code, 2);
    assert!(
        again.err.contains("already exists (use --force to overwrite)"),
        "{}",
        again.err
    );
    let forced = propel(&["init", p, "--force", "--quiet"]);
    assert_eq!((forced.code, forced.out.as_str()), (0, ""));
    let recipe = Recipe::from_toml(
        &std::fs::read_to_string(dir.path().join("propel.toml")).unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(
        recipe.server.eula,
        Some(false),
        "overwritten without --accept-eula"
    );
}

#[test]
fn init_rejects_bad_names_and_versions() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().to_str().unwrap();
    let r = propel(&["init", p, "--name", "Bad Name", "--json"]);
    assert_eq!(r.code, 2);
    assert_eq!(json_err(&r).error.code, ErrorCode::InvalidArgument);
    assert_eq!(propel(&["init", p, "--paper", "26.3 beta"]).code, 2);
    assert!(!dir.path().join("propel.toml").exists());
    // A directory name with nothing usable falls back to a fixed name.
    let weird = dir.path().join("!!!");
    assert_eq!(propel(&["init", weird.to_str().unwrap()]).code, 0);
    assert!(
        std::fs::read_to_string(weird.join("propel.toml"))
            .unwrap()
            .contains("name   = \"propel-server\"")
    );
}

#[test]
fn init_reports_io_failures_as_internal() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("not-a-dir");
    std::fs::write(&file, b"").unwrap();
    let r = propel(&["init", file.to_str().unwrap(), "--json"]);
    assert_eq!(r.code, 1, "{}", r.err);
    assert_eq!(json_err(&r).error.code, ErrorCode::Internal);
}

// ---- build (local checks) ------------------------------------------------------------------

fn write_recipe(dir: &Path, extra: &str) -> PathBuf {
    let text = format!("schema = 1\nname = \"t\"\n[server]\ntype = \"paper@26.3\"\neula = true\n{extra}");
    let p = dir.join("propel.toml");
    std::fs::write(&p, text).unwrap();
    p
}

#[test]
fn build_validates_locally_before_needing_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::create_dir_all(d.join("build/libs")).unwrap();
    std::fs::write(d.join("build/libs/a.jar"), b"PK").unwrap();
    std::fs::write(d.join("build/libs/b.jar"), b"PK").unwrap();
    let recipe = write_recipe(
        d,
        "[[plugins]]\nsource = \"path\"\npath = \"build/libs\"\n[[plugins]]\nsource = \"path\"\npath = \"build/libs/a.jar\"\n",
    );

    // Valid recipe (dir form and file form): the recipe checks pass and the build moves on to
    // the host (`build/tests.rs` covers what it needs there).
    let recipe_ok = |arg: &str| {
        let path = recipe_path(Path::new(arg));
        check_recipe(&path, Some("ok")).map(|_| ())
    };
    for arg in [d.to_str().unwrap(), recipe.to_str().unwrap()] {
        recipe_ok(arg).unwrap();
    }

    // A missing path plugin is a recipe error naming the recipe file.
    write_recipe(
        d,
        "[[plugins]]\nsource = \"path\"\npath = \"build/missing.jar\"\n",
    );
    let r = propel(&["build", d.to_str().unwrap(), "--json"]);
    assert_eq!(r.code, 2, "{}", r.err);
    let body = json_err(&r);
    assert_eq!(body.error.code, ErrorCode::RecipeInvalid);
    assert!(body.error.message.contains("propel.toml") && body.error.message.contains("build/missing.jar"));

    // Bad --name.
    write_recipe(d, "");
    assert_eq!(propel(&["build", d.to_str().unwrap(), "--name", "UPPER"]).code, 2);

    // Several problems are listed one per line.
    write_recipe(d, "[vm]\nvcpus = 0\nmemory_mib = 1\n");
    let r = propel(&["build", d.to_str().unwrap()]);
    assert_eq!(r.code, 2);
    assert!(
        r.err.contains("\n  - vm.memory_mib") && r.err.contains("\n  - vm.vcpus"),
        "{}",
        r.err
    );

    // Unknown keys and missing files.
    std::fs::write(d.join("propel.toml"), "schema = 1\nbogus = true\n").unwrap();
    assert_eq!(propel(&["build", d.to_str().unwrap()]).code, 2);
    let missing = propel(&["build", d.join("nope.toml").to_str().unwrap(), "--json"]);
    assert_eq!(missing.code, 5);
    assert_eq!(json_err(&missing).error.code, ErrorCode::NotFound);
}

#[test]
fn recipe_path_resolution() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(recipe_path(dir.path()), dir.path().join("propel.toml"));
    assert_eq!(
        recipe_path(Path::new("x/custom.toml")),
        PathBuf::from("x/custom.toml")
    );
}

#[test]
fn report_renders_both_formats() {
    let e = PropelError::RecipeInvalid {
        path: Some("p".into()),
        problems: vec!["a".into(), "b".into()],
    };
    let mut buf = Vec::new();
    report(&e, Out::plain(false, false, 0), &mut buf);
    assert_eq!(
        String::from_utf8(buf).unwrap(),
        "error[recipe_invalid]: invalid recipe p: a; b\n  - a\n  - b\n"
    );
    let mut buf = Vec::new();
    report(&e, Out::plain(true, false, 0), &mut buf);
    let body: ErrorBody = serde_json::from_slice(&buf).unwrap();
    assert_eq!(
        body.error.details.unwrap()["problems"],
        serde_json::json!(["a", "b"])
    );
}

#[test]
fn command_metadata_is_total() {
    use clap::Parser;
    for args in [
        &["setup"][..],
        &["init"],
        &["doctor"],
        &["build"],
        &["spawn", "s"],
        &["reset"],
        &["snap"],
        &["metadata", "set", "{}"],
        &["ls"],
        &["exec", "i", "l"],
        &["logs", "i"],
        &["ping", "t"],
        &["kill", "--all"],
        &["snapshots", "ls"],
        &["serve"],
        &["vm", "status"],
        &["connect", "--no-start"],
        &["uninstall", "--force", "--purge"],
        &["version"],
        &["debug", "logs"],
    ] {
        let cli = Cli::try_parse_from(std::iter::once("propel-engine").chain(args.iter().copied())).unwrap();
        assert_eq!(cli.cmd.name(), args[0]);
    }
    for unknown in ["frobnicate", "dev", "new", "create"] {
        let e = Cli::try_parse_from(["propel-engine", unknown]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::InvalidSubcommand, "{unknown}");
    }
}

#[test]
fn clap_errors_become_one_line_json() {
    let r = propel(&["--json", "spawn", "s", "--count", "65"]);
    assert_eq!(r.code, 2);
    let body: serde_json::Value = serde_json::from_str(r.err.trim()).unwrap();
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(msg.contains("65 is not in 1..=64"), "{msg}");
    assert!(!msg.contains("Usage") && !msg.contains('\n'), "{msg}");
    // A typo keeps clap's suggestion.
    let r = propel(&["--json", "doctor", "--jsn"]);
    let body: serde_json::Value = serde_json::from_str(r.err.trim()).unwrap();
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("unexpected argument '--jsn'") && msg.contains("tip:"),
        "{msg}"
    );
    // No subcommand: still JSON.
    let r = propel(&["--json"]);
    assert_eq!(r.code, 2);
    let body: serde_json::Value = serde_json::from_str(r.err.trim()).unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("requires a subcommand")
    );
    assert_eq!(clap_message(""), "invalid arguments");
}

#[test]
fn cli_defaults_come_from_the_api() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["propel-engine", "spawn", "s"]).unwrap();
    let Cmd::Spawn(a) = cli.cmd else { panic!() };
    assert_eq!(a.count, propel_proto::api::DEFAULT_SPAWN_COUNT);
    assert_eq!(a.timeout.as_millis(), propel_proto::api::DEFAULT_READY_TIMEOUT_MS);
    let cli = Cli::try_parse_from(["propel-engine", "exec", "i", "list"]).unwrap();
    let Cmd::Exec(a) = cli.cmd else { panic!() };
    assert_eq!(a.flags.idle.as_millis(), propel_proto::api::DEFAULT_EXEC_IDLE_MS);
    assert_eq!(
        a.flags.timeout.as_millis(),
        propel_proto::api::DEFAULT_EXEC_TIMEOUT_MS
    );
    assert!(Cli::try_parse_from(["propel-engine", "spawn", "s", "--count", "64"]).is_ok());
}

#[test]
fn spawn_wake_flags_become_the_requests_policy() {
    use clap::Parser;
    let spawn = |argv: &[&str]| {
        let cli = Cli::try_parse_from(
            ["propel-engine", "spawn", "s"]
                .into_iter()
                .chain(argv.iter().copied()),
        );
        let Cmd::Spawn(a) = cli.unwrap().cmd else { panic!() };
        crate::instances::spawn_request(&a, "s".into())
    };
    // Nothing asked: the daemon's defaults (on, 25 s, anyone).
    let r = spawn(&["--volume", "w"]).unwrap();
    assert_eq!(r.wake, None);
    let r = spawn(&["--volume", "w", "--no-wake-on-join"]).unwrap();
    assert_eq!(r.wake.as_ref().map(|w| w.on_join), Some(false));
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("players.txt");
    std::fs::write(&file, "# friends\nAlice\n\n  Bob  # the builder\n").unwrap();
    let r = spawn(&[
        "--volume",
        "w",
        "--known-players",
        file.to_str().unwrap(),
        "--wake-hold",
        "5s",
    ])
    .unwrap();
    let w = r.wake.unwrap();
    assert_eq!(w.known_players, Some(vec!["Alice".to_owned(), "Bob".to_owned()]));
    assert_eq!((w.hold_ms, w.on_join), (5000, true));
    let r = spawn(&["--volume", "w", "--wake-hold", "10s"]).unwrap();
    assert_eq!(r.wake.unwrap().known_players, None);
    let r = spawn(&["--volume", "w", "--known-players", file.to_str().unwrap()]).unwrap();
    assert_eq!(r.wake.unwrap().hold_ms, propel_proto::api::DEFAULT_WAKE_HOLD_MS);
    // An unreadable file names itself.
    let missing = d.path().join("nope.txt");
    let e = spawn(&["--volume", "w", "--known-players", missing.to_str().unwrap()]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("nope.txt"), "{e}");
    // A file with no name in it (comments, blank lines, CRLF) is refused: nobody could wake it.
    let empty = d.path().join("empty.txt");
    std::fs::write(&empty, "# nobody yet\r\n\r\n   \n").unwrap();
    let e = spawn(&["--volume", "w", "--known-players", empty.to_str().unwrap()]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("lists no player"), "{e}");
    std::fs::write(&empty, "Alice\r\n# x\r\n").unwrap();
    let r = spawn(&["--volume", "w", "--known-players", empty.to_str().unwrap()]).unwrap();
    assert_eq!(r.wake.unwrap().known_players, Some(vec!["Alice".to_owned()]));
    // The wake flags need a volume, and don't mix with --no-wake-on-join.
    for argv in [
        &["--no-wake-on-join"][..],
        &["--known-players", "f"],
        &["--wake-hold", "5s"],
        &["--volume", "w", "--no-wake-on-join", "--wake-hold", "5s"],
        &["--volume", "w", "--no-wake-on-join", "--known-players", "f"],
    ] {
        assert!(
            Cli::try_parse_from(
                ["propel-engine", "spawn", "s"]
                    .into_iter()
                    .chain(argv.iter().copied())
            )
            .is_err(),
            "{argv:?}"
        );
    }
}

#[test]
fn serve_max_asleep_defaults_to_64_and_stays_in_range() {
    use clap::Parser;
    let parse = |argv: &[&str]| {
        Cli::try_parse_from(["propel-engine", "serve"].into_iter().chain(argv.iter().copied()))
    };
    let Cmd::Serve(a) = parse(&[]).unwrap().cmd else {
        panic!()
    };
    assert_eq!(a.max_asleep, crate::cli::DEFAULT_MAX_ASLEEP);
    let Cmd::Serve(a) = parse(&["--max-asleep", "0"]).unwrap().cmd else {
        panic!()
    };
    assert_eq!(a.max_asleep, 0);
    assert!(parse(&["--max-asleep", "256"]).is_ok());
    assert!(parse(&["--max-asleep", "257"]).is_err());
}

mod ping {
    use super::*;
    use propel_core::mc::slp::read_packet;
    use std::net::{SocketAddr, TcpListener};

    /// A real Paper 26.3 build 273 status frame, captured from a live server.
    pub(super) const REAL_STATUS: &[u8] =
        include_bytes!("../../propel-core/tests/golden/mc/slp-status-paper-26.3-b273.bin");

    /// Answers one ping like Paper did: the captured status, then the pong echoing the token.
    pub(super) fn paper(status: &'static [u8]) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = read_packet(&mut s).unwrap();
            let _ = read_packet(&mut s).unwrap();
            s.write_all(status).unwrap();
            if let Ok((_, token)) = read_packet(&mut s) {
                let mut pong = vec![0x09, 0x01];
                pong.extend_from_slice(&token);
                let _ = s.write_all(&pong);
            }
        });
        a
    }

    #[test]
    fn pings_a_real_paper_status_response() {
        let a = paper(REAL_STATUS).to_string();
        let r = propel(&["ping", &a, "--json"]);
        assert_eq!(r.code, 0, "{}", r.err);
        let v: Value = serde_json::from_str(r.out.trim()).unwrap();
        assert_eq!(
            (v["version"].as_str(), v["protocol"].as_i64()),
            (Some("Paper 26.3"), Some(777))
        );
        assert_eq!(v["players"]["max"], 20);
        let a = paper(REAL_STATUS).to_string();
        let r = propel(&["ping", &a]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(
            r.out.starts_with(&format!(
                "✓ {a}  Paper 26.3 (protocol 777)  0/20 players  \"A Minecraft Server\"  "
            )),
            "{}",
            r.out
        );
    }

    #[test]
    fn hidden_player_counts_render_as_unknown() {
        let r = propel_core::mc::slp::SlpResult {
            address: "a:1".into(),
            version: "v".into(),
            protocol: 1,
            players: None,
            motd: "m".into(),
            latency_ms: 1.0,
            total_ms: 2.0,
        };
        let s = crate::ui::Style::PLAIN;
        assert_eq!(
            crate::ping::render(&r, s),
            "✓ a:1  v (protocol 1)  ?/? players  \"m\"  1.0 ms"
        );
    }

    #[test]
    fn ping_failures_have_codes() {
        // An instance name: the daemon is asked (none runs here).
        let d = tempfile::tempdir().unwrap();
        let r = run_in(d.path(), &["--json", "ping", "lp-demo"]);
        assert_eq!(r.code, ErrorCode::DaemonUnreachable.exit_code());
        assert_eq!(
            json_err(&propel(&["--json", "ping", "host:notaport"])).error.code,
            ErrorCode::InvalidArgument
        );
        // Refused.
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        assert_eq!(
            json_err(&propel(&["--json", "ping", &free])).error.code,
            ErrorCode::NotFound
        );
        // Accepts, never answers.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let silent = l.local_addr().unwrap().to_string();
        let r = propel(&["--json", "ping", &silent, "--timeout", "200ms"]);
        assert_eq!(json_err(&r).error.code, ErrorCode::Timeout, "{}", r.err);
        // Speaks something else: no Minecraft server there.
        let a = paper(b"\x03\x00\x01x");
        let r = propel(&["--json", "ping", &a.to_string()]);
        assert_eq!(json_err(&r).error.code, ErrorCode::NotFound);
        assert!(r.err.contains("not answering as a Minecraft server"), "{}", r.err);
        drop(l);
        // A bare IP takes the game port.
        assert_eq!(
            crate::ping::address("127.0.0.1").unwrap().unwrap(),
            ["127.0.0.1:25565".parse::<SocketAddr>().unwrap()]
        );
        // A name resolving to several addresses: the one that answers wins.
        let a = paper(REAL_STATUS);
        let r = propel(&["--json", "ping", &format!("localhost:{}", a.port())]);
        assert_eq!(r.code, 0, "{}", r.err);
    }
}

#[test]
fn instance_commands_parse_their_flags() {
    use crate::cli::WaitArg;
    for args in [
        &["spawn"][..],
        &["spawn", "lp-demo", "--replace"],
        &["reset"],
        &["reset", "ins_1", "--timeout", "10s"],
        &["snap", "a", "--name", "midgame", "--fork", "2", "--timeout", "1m"],
        &["checkpoint", "--fork", "64"],
        &["metadata", "set", "a", "{\"k\": 1}"],
        &["spawn", "lp-demo", "--metadata", "@meta.json"],
        &[
            "spawn",
            "lp-demo",
            "--count",
            "4",
            "--clock-offset",
            "-24h",
            "--wait",
            "none",
            "--wait-capacity",
            "1m",
        ],
        &["spawn", "lp-demo", "--clock-offset", "+30d", "--rebuild-stale"],
        &["kill", "--all"],
        &["kill", "a", "b", "--ignore-missing"],
        &["kill", "--snapshot", "lp-demo"],
        &["ls", "--all", "--snapshot", "x"],
        &[
            "exec",
            "ins_1",
            "lp creategroup x",
            "--expect",
            "created",
            "--idle",
            "100ms",
            "--timeout",
            "5s",
        ],
        &["exec", "ins_1", "--shell", "--", "cat", "/proc/meminfo"],
        &["logs", "ins_1", "-f", "--from", "10"],
        &["ping", "lp-demo", "--timeout", "1s"],
    ] {
        Cli::try_parse_from(std::iter::once("propel-engine").chain(args.iter().copied()))
            .unwrap_or_else(|e| panic!("{args:?}: {e}"));
    }
    for bad in [
        &["snap", "--fork", "65"][..],
        &["metadata", "set"],
        &["metadata", "set", "a", "{}", "x"],
    ] {
        assert!(
            Cli::try_parse_from(std::iter::once("propel-engine").chain(bad.iter().copied())).is_err(),
            "{bad:?}"
        );
    }
    let cli = Cli::try_parse_from(["propel-engine", "checkpoint"]).unwrap();
    let Cmd::Snap(a) = cli.cmd else { panic!() };
    assert_eq!(
        (a.forks_of().unwrap(), a.timeout.as_millis(), a.name.as_deref()),
        ((0, None), 30_000, None)
    );
    // `--fork` alone is one fork, before or after the instance; with a count, the count.
    let snap = |args: &[&str]| {
        let cli = Cli::try_parse_from(["propel-engine", "snap"].iter().chain(args)).unwrap();
        let Cmd::Snap(a) = cli.cmd else { panic!() };
        a
    };
    for (args, want) in [
        (&["a", "--fork"][..], (1, Some("a"))),
        (&["--fork", "a"], (1, Some("a"))),
        (&["--fork"], (1, None)),
        (&["--fork", "3", "a"], (3, Some("a"))),
        (&["--fork=2", "a"], (2, Some("a"))),
        (&["a", "--fork", "0"], (0, Some("a"))),
    ] {
        assert_eq!(snap(args).forks_of().unwrap(), want, "{args:?}");
    }
    // A word after `--fork` with an instance besides: neither is guessed.
    assert!(snap(&["--fork", "b", "a"]).forks_of().is_err());
    // The backing is the daemon's (`serve --memory-backing`), not a spawn's.
    assert!(Cli::try_parse_from(["propel-engine", "spawn", "s", "--memory-backing", "uffd"]).is_err());
    let cli = Cli::try_parse_from([
        "propel-engine",
        "spawn",
        "s",
        "--no-inject-entropy",
        "--wait",
        "none",
    ])
    .unwrap();
    let Cmd::Spawn(a) = cli.cmd else { panic!() };
    assert!(a.no_inject_entropy);
    assert_eq!(a.wait, WaitArg::None);
    assert_eq!(a.timeout.as_millis(), 30_000, "30 s by default");
    let cli = Cli::try_parse_from(["propel-engine", "spawn"]).unwrap();
    let Cmd::Spawn(a) = cli.cmd else { panic!() };
    assert!(!a.no_inject_entropy && a.snapshot.is_none());
    let cli = Cli::try_parse_from(["propel-engine", "serve", "--memory-backing", "hugetlb-2m"]).unwrap();
    let Cmd::Serve(a) = cli.cmd else { panic!() };
    assert_eq!(
        a.memory_backing,
        crate::cli::MemoryBackingArg::Hugetlb,
        "the spec's name is an alias"
    );
}

mod daemon;

#[test]
fn the_memory_hint_goes_only_on_memory_refusals_without_a_hint() {
    let cap = |resource: &str| PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: resource.into(),
        need: 1,
        available: 0,
        retry_after_s: 5,
    };
    let e = capacity_hint(cap("2 MiB hugepages"));
    assert_eq!(hint(&e).as_deref(), Some(crate::wsl::WSL_MEMORY_HINT));
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);
    assert_eq!(e.retry_after_s(), Some(5), "still retryable after {} s", 5);
    for other in [
        "instances: all 8 of this daemon's slots are in use",
        "network slots: every slot is locked",
        "space for a memory dump in /var/lib/propel/snapshots/.staging",
    ] {
        assert_eq!(hint(&capacity_hint(cap(other))), None, "{other}");
    }
    // A spawn refused while queued behind a request short of memory: the hint; behind one
    // short of slots, or of a turn it never got: none.
    let queued = |resource: &str, unit: &str| PropelError::CapacityExhausted {
        unit: unit.into(),
        resource: format!(
            "{resource} (still queued when --wait-capacity ran out; the request ahead of it waits for this)"
        ),
        need: 1024,
        available: 300,
        retry_after_s: 5,
    };
    let e = capacity_hint(queued("2 MiB hugepages", "pages"));
    assert_eq!(hint(&e).as_deref(), Some(crate::wsl::WSL_MEMORY_HINT));
    for (resource, unit) in [("network slots", "slots"), ("capacity", "instances")] {
        assert_eq!(hint(&capacity_hint(queued(resource, unit))), None, "{resource}");
    }
    // Counted in slots or instances, whatever the resource says: no memory hint.
    for unit in ["slots", "instances"] {
        let e = PropelError::CapacityExhausted {
            unit: unit.into(),
            resource: "asleep gateways: --max-asleep 4 reached".into(),
            need: 1,
            available: 0,
            retry_after_s: 5,
        };
        assert_eq!(hint(&capacity_hint(e)), None, "{unit}");
    }
    // A hint of its own is kept; other errors pass through.
    let own = hinted(
        ErrorCode::CapacityExhausted,
        "full",
        "propel-engine kill --all",
        serde_json::json!({}),
    );
    assert_eq!(
        hint(&capacity_hint(own)).as_deref(),
        Some("propel-engine kill --all")
    );
    let other = capacity_hint(PropelError::InvalidArgument("x".into()));
    assert_eq!((other.code(), hint(&other)), (ErrorCode::InvalidArgument, None));
    // A reported refusal without details still gets the hint.
    let bare = PropelError::Reported(propel_proto::ErrorObject::new(
        ErrorCode::CapacityExhausted,
        "capacity exhausted",
    ));
    assert_eq!(
        hint(&capacity_hint(bare)).as_deref(),
        Some(crate::wsl::WSL_MEMORY_HINT)
    );
}

#[test]
fn an_error_line_never_restates_its_code() {
    use crate::after_code;
    assert_eq!(after_code("internal", "internal error: boom"), "boom");
    assert_eq!(after_code("invalid_argument", "invalid argument: --x"), "--x");
    assert_eq!(
        after_code("env_unsupported", "environment unsupported: no KVM"),
        "no KVM"
    );
    assert_eq!(after_code("boot_failed", "boot failed: exit 1"), "exit 1");
    // Anything else, or nothing after the prefix, is the message as it is.
    assert_eq!(
        after_code("timeout", "timed out after 2 s"),
        "timed out after 2 s"
    );
    assert_eq!(after_code("internal", "internal error: "), "internal error: ");
    assert_eq!(
        after_code("not_found", "instance \"x\" not found"),
        "instance \"x\" not found"
    );
    let mut err = Vec::new();
    crate::report(
        &propel_core::PropelError::Internal("boom".into()),
        crate::Out::plain(false, false, 0),
        &mut err,
    );
    assert_eq!(String::from_utf8(err).unwrap(), "error[internal]: boom\n");
}
