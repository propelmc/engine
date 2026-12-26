//! Layered builds ([`crate::build::layered`]) against the guest's own code with a scripted load agent.

use super::*;
use crate::behind::Behind;
use crate::build::layered::{Bases, CloneFrom, WantedBase};
use crate::layers::{BaseOf, is_base, is_layered, layering};
use propel_proto::api::Layering;
use std::sync::atomic::AtomicBool;

const THREE: &str = r#"plugins = ["./plugins"]
[server]
type = "paper@26.3"
eula = true
[snapshot]
warmup = [ { line = "lp creategroup base", expect = "successfully created", timeout = "5s" } ]
settle = "10ms"
prep = false
"#;

/// Version `v` of plugin `name`.
fn put(fx: &Fx, name: &str, v: u32) {
    put_with(fx, name, v, "");
}

/// The same, with one more line in its `plugin.yml`.
fn put_with(fx: &Fx, name: &str, v: u32, line: &str) {
    let its_name = name.to_uppercase();
    let yml = format!("name: {its_name}\nmain: x.Y\nversion: {v}\n{line}\n");
    let files = [("plugin.yml", yml.as_bytes(), true)];
    crate::jar::tests::write_jar(&fx.dir.join("plugins"), &format!("{name}.jar"), &files);
}

/// Plugins A, B and C, on a host that restores bases from `clones`.
fn three(clones: CloneFrom) -> Fx {
    let mut fx = Fx::new();
    fx.clones.set(Some(clones));
    fx.hv.bake_serves.set(true);
    if clones == CloneFrom::Hot {
        fx.hot_kind = HotKind::Disk;
    }
    for name in ["a", "b", "c"] {
        put(&fx, name, 1);
    }
    fx
}

fn try_build(fx: &Fx, recipe: &str, opts: &BuildOptions) -> (Result<Built>, Vec<String>) {
    let (r, events) = fx.build_with(online(), &fx.recipe(recipe), None, opts);
    (r, events.into_iter().map(|(_, m)| m).collect())
}

fn build(fx: &Fx) -> (Built, Vec<String>) {
    let (r, events) = try_build(fx, THREE, &BuildOptions::default());
    (r.unwrap(), events)
}

/// The base that would make the next build quicker.
fn wanted(b: &Built) -> Option<WantedBase> {
    b.bases.as_ref()?.base.clone()
}

fn try_base(fx: &Fx, want: &WantedBase) -> Result<Option<Manifest>> {
    try_base_and(fx, want, &mut |_| ())
}

/// `seen` hears what it does.
fn try_base_and(fx: &Fx, want: &WantedBase, seen: &mut dyn FnMut(&str)) -> Result<Option<Manifest>> {
    let h = http(online());
    fx.builder(&h, None).make_base(want, &mut |_, m| seen(&m))
}

/// How many snapshots there are, bases too.
fn snapshots_in(fx: &Fx) -> usize {
    snapshots::list(&fx.store).unwrap().len()
}

/// [`three`] once it was built, A changed, and there is a base without it.
fn with_base(clones: CloneFrom) -> (Fx, Manifest) {
    let fx = three(clones);
    build(&fx);
    put(&fx, "a", 2);
    let (b, _) = build(&fx);
    let base = try_base(&fx, &wanted(&b).unwrap()).unwrap().unwrap();
    put(&fx, "a", 3);
    (fx, base)
}

/// What `b` says of itself. What it says of the next base is true of any build.
fn how(b: &Built) -> Layering {
    let l = layering(&b.manifest).unwrap();
    let has_room = l.reason.as_deref() != Some("no_room");
    let next = wanted(b).filter(|_| has_room).map(|base| base.without);
    if !b.cached {
        assert_eq!(l.next_late, next.unwrap_or_default(), "{l:?}");
    }
    l
}

fn counts(fx: &Fx) -> (usize, usize, usize) {
    let c = fx.calls();
    (c.boots.len(), c.clones.len(), c.loads.len())
}

fn files_in(dir: &Path) -> Vec<String> {
    let files = std::fs::read_dir(dir).into_iter().flatten();
    files
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn plugins_in(image: &Path) -> Vec<String> {
    let listing = std::fs::read_to_string(image).unwrap();
    let jars = listing.lines().filter(|l| l.starts_with("plugins/"));
    jars.map(str::to_owned).collect()
}

#[test]
fn a_changed_plugin_is_loaded_into_a_base() {
    for clones in [CloneFrom::Chunks, CloneFrom::Hot] {
        let fx = three(clones);
        // Nothing is known of the server yet, and there is nothing to say about that.
        let (first, events) = build(&fx);
        assert_eq!(
            (how(&first).used, how(&first).reason.as_deref()),
            (false, Some("first_build"))
        );
        assert!(wanted(&first).is_none() && !events.iter().any(|m| m.contains("whole build")));
        assert!(first.manifest.stats.contains_key("layers_ms"));
        let scans = || {
            files_in(&fx.store.layers_dir())
                .iter()
                .filter(|f| f.starts_with("uses"))
                .count()
        };
        assert_eq!(scans(), 0, "whom their code asks for doesn't matter yet");

        put(&fx, "a", 2);
        let (second, events) = build(&fx);
        assert_eq!(how(&second).reason.as_deref(), Some("no_base"));
        assert!(
            events.contains(&"whole build: there is no snapshot without A yet".into()),
            "{events:?}"
        );
        assert_eq!(how(&second).next_late, ["A"]);
        let stored = snapshots::load(&fx.store, &second.manifest.id).unwrap();
        assert_eq!(stored, second.manifest);
        assert_eq!(scans(), 3, "of each jar one");
        let want = wanted(&second).unwrap();
        assert_eq!(want.without, ["A"]);
        let base = try_base(&fx, &want).unwrap().unwrap();
        assert!(is_base(&base) && !is_layered(&base) && base.name.is_none());
        let own = PathBuf::from(&base.artifacts.images[1].path);
        assert_eq!(plugins_in(&own), ["plugins/b.jar", "plugins/c.jar"]);
        // One tier: the one that it is restored from.
        let tiers = &base.artifacts.mem.tiers;
        let is_hot = clones == CloneFrom::Hot;
        assert_eq!((tiers.hot.is_some(), tiers.disk.is_some()), (is_hot, !is_hot));
        // Of the dumps in RAM a base's is the one that no server maps. With the hot tier on a disk none is there.
        let dumps: &[bool] = if is_hot { &[] } else { &[true, true, false] };
        assert_eq!(*fx.pool.becomes_hot.borrow(), dumps);
        // Its warmup line may be A's, or matter to what comes after it.
        let log = std::fs::read_to_string(fx.store.snapshot_dir(&base.id).join("boot.log")).unwrap();
        assert!(!log.contains("successfully created") && !base.stats.contains_key("warmup_join_ms"));
        let of = BaseOf::read(&base).unwrap();
        assert_eq!(
            (of.with, of.without),
            (vec!["B".into(), "C".into()], vec!["A".into()])
        );
        assert!(of.at_ready && of.log_ready > 0);
        assert!(try_base(&fx, &want).unwrap().is_none(), "one is enough");

        put(&fx, "a", 3);
        let before = counts(&fx);
        let (third, events) = build(&fx);
        assert_eq!(counts(&fx), (before.0, before.1 + 1, before.2 + 1), "{events:?}");
        let c = fx.calls();
        assert_eq!(c.loads.last().unwrap(), &["plugins/a.jar"]);
        let clone = c.clones.last().unwrap();
        assert_eq!(
            clone.vmstate,
            fx.store.snapshot_dir(&base.id).join(store::VMSTATE)
        );
        assert!(clone.drives.iter().any(|d| d.path == own), "the base's image");
        drop(c);
        let l = how(&third);
        assert_eq!((l.used, l.base.as_deref()), (true, Some(base.id.as_str())));
        assert_eq!(
            (l.late, l.problems),
            (vec!["A".to_owned()], vec!["[A] no database".to_owned()])
        );
        assert!(l.reason.is_none() && wanted(&third).is_none());
        assert!(
            events.contains(&"loading A into it".into())
                && events.contains(&"late plugins: [A] no database".into())
        );
        // It goes through all that a whole build's does, but for the start.
        for stat in [
            "restore_ms",
            "load_plugins_ms",
            "warmup_ms",
            "warmup_join_ms",
            "warmup_join_unload_ms",
            "settle_ms",
            "checks_ms",
            "snapshot_create_ms",
        ] {
            let stats = &third.manifest.stats;
            assert!(stats.contains_key(stat), "{stat}: {stats:?}");
        }
        assert!(
            third.manifest.stats["settle_ms"].as_f64().unwrap() > 10.0,
            "longer than the recipe's"
        );
        let log =
            std::fs::read_to_string(fx.store.snapshot_dir(&third.manifest.id).join("boot.log")).unwrap();
        let at = log
            .find(&format!("# A loaded into the running server of base {}", base.id))
            .unwrap();
        assert!(
            log.find("Done (").unwrap() < at && at < log.find("successfully created").unwrap(),
            "{log}"
        );
        // It is the recipe's: found again, unless it is to be whole.
        let r = recorded_recipe(&fx.store, &third.manifest.fingerprint.recipe_hash).unwrap();
        assert_eq!(r.artifacts.iter().filter(|a| a.is_plugin_jar()).count(), 3);
        let (again, _) = build(&fx);
        assert!(again.cached && again.manifest.id == third.manifest.id);
        let whole = THREE.replace("prep = false", "prep = false\nlayers = false");
        let (r, _) = try_build(&fx, &whole, &BuildOptions::default());
        let r = r.unwrap();
        assert!(!r.cached && wanted(&r).is_none());
        assert_eq!(how(&r).reason.as_deref(), Some("disabled"));
        // Whoever makes the base that an earlier build wanted needn't any more.
        assert!(r.bases.unwrap().is_instead_of(&want));

        // A removed plugin was never in it, and B changes for the first time.
        std::fs::remove_file(fx.dir.join("plugins/a.jar")).unwrap();
        let before = counts(&fx);
        let (without, _) = build(&fx);
        assert_eq!(
            counts(&fx),
            (before.0, before.1 + 1, before.2),
            "there is nothing to load"
        );
        assert!(how(&without).used && how(&without).late.is_empty());
        put(&fx, "b", 2);
        let (b, _) = build(&fx);
        assert_eq!(how(&b).reason.as_deref(), Some("no_base"));
        assert_eq!(wanted(&b).unwrap().without, ["B"]);
        fx.assert_clean();
    }
}

#[test]
fn a_base_is_nobodys_snapshot() {
    let (fx, base) = with_base(CloneFrom::Chunks);
    // The recipe that it has, but for the warmup line.
    std::fs::remove_file(fx.dir.join("plugins/a.jar")).unwrap();
    let bare = bare().replace("settle = \"10ms\"", "settle = \"0s\"\nwarmup_join = false");
    let (r, _) = try_build(&fx, &bare, &BuildOptions::default());
    let r = r.unwrap();
    assert!(!r.cached && r.manifest.id != base.id);
    assert_eq!(r.manifest.fingerprint, base.fingerprint);
}

/// [`THREE`] without its warmup line.
fn bare() -> String {
    let lines: Vec<_> = THREE.lines().filter(|l| !l.starts_with("warmup")).collect();
    lines.join("\n") + "\n"
}

/// What a warmup line does may matter to a player's visit and to the ticks. So a base for a recipe with some
/// has had neither, and one for a recipe without has.
#[test]
fn a_base_is_as_far_as_its_recipes_warmup_lets_it() {
    let (fx, at_ready) = with_base(CloneFrom::Chunks);
    let build = |recipe: &str| try_build(&fx, recipe, &BuildOptions::default()).0.unwrap();
    let b = build(&bare());
    assert_eq!(
        how(&b).reason.as_deref(),
        Some("no_base"),
        "the other one's is of no use to it"
    );
    let want = wanted(&b).unwrap();
    let visited = try_base(&fx, &want).unwrap().unwrap();
    assert!(visited.stats.contains_key("warmup_join_ms") && !BaseOf::read(&visited).unwrap().at_ready);
    put(&fx, "a", 4);
    for (recipe, base) in [(THREE, &at_ready), (&bare(), &visited)] {
        let b = build(recipe);
        assert_eq!(how(&b).base.as_ref(), Some(&base.id));
        // Either way the plugin has had a visit.
        assert!(b.manifest.stats.contains_key("warmup_join_ms"));
    }
}

/// Builds `fx`'s recipe anew, but knowing what went wrong before, which `--force` would forget.
fn build_again(fx: &Fx, opts: &BuildOptions) -> (Built, Vec<String>) {
    for m in snapshots::list(&fx.store)
        .unwrap()
        .into_iter()
        .filter_map(snapshots::Entry::ok)
    {
        if !is_base(&m) {
            std::fs::remove_dir_all(fx.store.snapshot_dir(&m.id)).unwrap();
        }
    }
    let (r, events) = try_build(fx, THREE, opts);
    (r.unwrap(), events)
}

#[test]
fn what_does_not_load_is_built_whole_and_not_tried_again() {
    #[derive(Default)]
    struct Case {
        fail: Option<Fail>,
        /// What the server says, and what it logs.
        says: Option<&'static str>,
        logs: Option<&'static str>,
        looks_for: Option<&'static str>,
        off_late: Option<&'static str>,
        reason: &'static str,
        detail: &'static str,
        /// The reason of the next build of the same, and of one with another version of A (none: layered).
        again: &'static str,
        other: &'static str,
    }
    let failed = || Case {
        reason: "load_failed",
        again: "failed_before",
        ..Case::default()
    };
    let cases = [
        Case {
            says: Some("failed\tA did not enable: no\n"),
            detail: "A didn't load into a running server: A did not enable",
            ..failed()
        },
        Case {
            logs: Some("boom at noon"),
            detail: "the server logged: ",
            ..failed()
        },
        // The warmup line is logged when the server is ready: no whole build looks at that.
        Case {
            looks_for: Some("successfully created"),
            ..Case::default()
        },
        // It turns itself off, a moment later.
        Case {
            off_late: Some("A"),
            detail: "A didn't load into a running server: A was off before the snapshot",
            ..failed()
        },
        // It turns off B, of the base. Every version of it may.
        Case {
            off_late: Some("B"),
            detail: "A didn't load into a running server: B was off before the snapshot",
            other: "failed_before",
            ..failed()
        },
        Case {
            says: Some("loaded\tA\t1.0\nloaded\tD\t1.0\nok\n"),
            detail: "the server says that it loaded A, D",
            ..failed()
        },
        Case {
            says: Some("refused\tA needs D, which isn't there\tA\n"),
            reason: "refused",
            detail: "A didn't load into a running server: A needs D",
            other: "failed_before",
            ..failed()
        },
        // It runs, but in another server than a start gives.
        Case {
            says: Some("unlike\tA\tA makes land\n"),
            reason: "needs_start",
            detail: "A makes land",
            other: "failed_before",
            ..failed()
        },
        Case {
            logs: Some("[A] No news: java.net.UnknownHostException: news.example"),
            reason: "needs_bake",
            detail: "A found no network, which a bake would have given it: ",
            other: "failed_before",
            ..failed()
        },
        // Nobody knows whose it is, so it is only held against this version.
        Case {
            logs: Some("No news: java.net.UnknownHostException: news.example"),
            reason: "needs_bake",
            detail: "somebody found no network, which a bake would have given, after A got into",
            ..failed()
        },
        // B found as much after the start of a whole build.
        Case {
            logs: Some("[B] No news: java.net.UnknownHostException: news.example"),
            ..Case::default()
        },
        // Nor would a bake have had a database on this very machine.
        Case {
            logs: Some("[A] No data: java.net.ConnectException: Connection refused"),
            ..Case::default()
        },
        // The server itself does so too, whatever its plugins, and tries again for as long as it runs.
        Case {
            logs: Some("Caused by: java.net.UnknownHostException: discovery.minecraftservices.com"),
            ..Case::default()
        },
        // The base's doing, and this one's alone.
        Case {
            fail: Some(Fail::Restore),
            reason: "base_failed",
            detail: "can't be used: ",
            again: "no_base",
            other: "no_base",
            ..Case::default()
        },
        // The host's, which says nothing of the plugins or the base.
        Case {
            fail: Some(Fail::PauseClone),
            reason: "snapshot_failed",
            detail: "no snapshot could be made of a server that got A while it ran: ",
            again: "snapshot_failed",
            ..Case::default()
        },
        // B ran when the base was made, and turned itself off since.
        Case {
            says: Some("off\tB\n"),
            reason: "base_failed",
            detail: "can't be used: B doesn't run in it any more",
            again: "no_base",
            other: "no_base",
            ..Case::default()
        },
        Case {
            says: Some("unable\tit has no CraftServer\n"),
            reason: "server_type",
            detail: "this server takes no plugins once it runs: it has no CraftServer",
            again: "server_type",
            other: "server_type",
            ..Case::default()
        },
    ];
    for c in cases {
        let (fx, _) = with_base(CloneFrom::Chunks);
        fx.hv.fail.set(c.fail.unwrap_or(Fail::None));
        fx.hv.load_says.set(c.says);
        fx.hv.load_logs.set(c.logs);
        fx.hv.off_late.set(c.off_late);
        let opts = BuildOptions {
            fail_on_log: vec![c.looks_for.unwrap_or("boom").into()],
            ..Default::default()
        };
        let before = counts(&fx);
        let (r, events) = try_build(&fx, THREE, &opts);
        let l = how(&r.unwrap());
        assert_eq!(l.reason.as_deref().unwrap_or_default(), c.reason, "{l:?}");
        if l.used {
            continue;
        }
        let detail = l.detail.unwrap();
        assert!(detail.contains(c.detail), "{detail}");
        let is_said = events.contains(&format!("whole build: {detail}"));
        assert_eq!(is_said, c.reason != "server_type", "{events:?}");
        assert_eq!((counts(&fx).0, counts(&fx).1), (before.0 + 1, before.1 + 1));

        let (r, _) = build_again(&fx, &opts);
        assert_eq!(how(&r).reason.as_deref(), Some(c.again));
        let is_tried = c.again == c.reason && c.again != "server_type";
        let tries = counts(&fx).1 - before.1;
        assert_eq!(tries, 1 + usize::from(is_tried), "{}", c.detail);
        fx.assert_clean();
        // Unless somebody wants to see it.
        if c.again == "failed_before" {
            let force = BuildOptions {
                force: true,
                ..opts.clone()
            };
            let l = how(&try_build(&fx, THREE, &force).0.unwrap());
            assert_eq!(l.reason.as_deref(), Some(c.reason));
        }
        put(&fx, "a", 4);
        fx.hv.fail.set(Fail::None);
        fx.hv.load_says.set(None);
        fx.hv.load_logs.set(None);
        fx.hv.off_late.set(None);
        let l = how(&build(&fx).0);
        assert_eq!(l.reason.as_deref().unwrap_or_default(), c.other, "{}", c.detail);
    }
}

/// How a build with another A goes, where the plugins share a command like this: how many were loaded into a base,
/// and why it was whole then, if it was.
fn went(fx: &Fx, shares: Option<Shares>, version: u32) -> (usize, String, String) {
    fx.hv.shares.set(shares);
    put(fx, "a", version);
    let (before, l) = (counts(fx), how(&build(fx).0));
    let tries = counts(fx).1 - before.1;
    (tries, l.reason.unwrap_or_default(), l.detail.unwrap_or_default())
}

fn needs_start(why: &str) -> (usize, String, String) {
    (1, "needs_start".to_owned(), why.to_owned())
}

/// Late, a plugin comes after all others, and at a start it may not. The first build with such a command is whole,
/// as only a start shows whose it is there; the next ones only are if it is another's.
#[test]
fn a_command_that_two_plugins_have_is_whose_it_is_after_a_start() {
    let shares = |start, late| Shares {
        plugins: ["A", "B"],
        start: Some(start),
        late: Some(late),
        later: false,
    };
    let is_open = "only a start shows which of A and B gets the command /x";
    let (whole, layered) = (|why: &str| needs_start(why), (1, String::new(), String::new()));
    for later in [false, true] {
        let (fx, base) = with_base(CloneFrom::Chunks);
        let some = |start, late| {
            Some(Shares {
                later,
                ..shares(start, late)
            })
        };
        assert_eq!(went(&fx, some("B", "B"), 3), whole(is_open));
        assert_eq!(went(&fx, some("B", "B"), 4), layered);
        assert_eq!(
            how(&build(&fx).0).base,
            Some(base.id),
            "nobody was to blame for the first"
        );
        // A has it now, where it comes last.
        let why = "a start gives the command /x of A and B to B";
        assert_eq!(went(&fx, some("B", "A"), 5), whole(why));
        let (tries, reason, _) = went(&fx, some("B", "A"), 6);
        assert_eq!(
            (tries, reason.as_str()),
            (0, "failed_before"),
            "whichever version it is"
        );
        // Another version of B may leave it alone.
        put(&fx, "b", 2);
        let (_, reason, _) = went(&fx, None, 7);
        assert_eq!(reason, "no_base");
        fx.assert_clean();
    }

    // Of two in the base, if the load has changed it.
    let (fx, _) = with_base(CloneFrom::Chunks);
    let others = Shares {
        plugins: ["B", "C"],
        ..shares("B", "C")
    };
    let why = "only a start shows which of B and C gets the command /x";
    assert_eq!(went(&fx, Some(others), 3), whole(why));
    let why = "a start gives the command /x of B and C to B";
    assert_eq!(went(&fx, Some(others), 4), whole(why));

    // Whoever waits for a start that shows it would wait for ever. This version is to blame, not the next.
    let (fx, _) = with_base(CloneFrom::Chunks);
    let never = Shares {
        start: None,
        ..shares("", "A")
    };
    assert_eq!(went(&fx, Some(never), 3), whole(is_open));
    let (r, _) = build_again(&fx, &BuildOptions::default());
    let l = how(&r);
    assert_eq!(l.reason.as_deref(), Some("failed_before"));
    let why = "no start has the command /x of A and B as a running server has it then";
    assert!(l.detail.unwrap().contains(why));
    assert_eq!(went(&fx, Some(never), 4), whole(is_open));
}

/// Whom a start enables first may depend on a plugin that names one of them. So two in the base may share a command
/// that another one of them gets once such a late one starts with them, and the load, which doesn't touch it, says
/// nothing of that.
#[test]
fn a_command_that_two_in_the_base_have_is_whose_it_is_after_a_start_with_the_late_one() {
    let starts = |to| {
        Some(Shares {
            plugins: ["B", "C"],
            start: Some(to),
            late: None,
            later: false,
        })
    };
    const AFTER_C: &str = "softdepend: [C]";
    // A base in which `to` gets it, once there was a whole build in which `with_a` does. `b` is in B's plugin.yml.
    let made_with = |b, with_a, to| {
        let fx = three(CloneFrom::Chunks);
        put_with(&fx, "b", 1, b);
        fx.hv.shares.set(starts(with_a));
        build(&fx);
        put_with(&fx, "a", 2, AFTER_C);
        let want = wanted(&build(&fx).0).unwrap();
        fx.hv.shares.set(starts(to));
        let base = try_base(&fx, &want).unwrap().unwrap();
        assert_eq!(BaseOf::read(&base).unwrap().shared[0].has, to);
        fx.hv.shares.set(starts(with_a));
        (fx, base)
    };
    let made = |with_a, to| made_with("", with_a, to);
    let try_a = |fx: &Fx, version, line| {
        put_with(fx, "a", version, line);
        let (before, l) = (counts(fx), how(&build(fx).0));
        (counts(fx).1 - before.1, l)
    };

    let (fx, base) = made("C", "C");
    let (_, l) = try_a(&fx, 3, AFTER_C);
    assert_eq!(l.base, Some(base.id), "{l:?}");
    fx.assert_clean();

    let (fx, _) = made("C", "B");
    let why = "a start gives the command /x of B and C to C, and one without A to B";
    let (tries, l) = try_a(&fx, 3, AFTER_C);
    assert_eq!(
        (tries, l.reason.as_deref(), l.detail.as_deref()),
        (0, Some("needs_start"), Some(why)),
        "that is known before anything is restored"
    );
    let (_, l) = try_a(&fx, 4, AFTER_C);
    assert_eq!(
        l.reason.as_deref(),
        Some("failed_before"),
        "whichever version it is"
    );
    fx.assert_clean();

    // Beside one more plugin no start has shown it yet. That only matters if a late one names one of the two.
    // That B comes up before the worlds, and so before A, moves nobody.
    for b in ["", "load: STARTUP"] {
        let (fx, base) = made_with(b, "C", "B");
        put(&fx, "d", 1);
        let (_, l) = try_a(&fx, 3, "");
        assert_eq!(l.base, Some(base.id), "{b}: {l:?}");
    }
    let (fx, _) = made("C", "B");
    put(&fx, "d", 1);
    let (_, l) = try_a(&fx, 3, AFTER_C);
    let why = "only a start shows which of B and C gets the command /x";
    assert_eq!(l.detail.as_deref(), Some(why));
    let (_, l) = try_a(&fx, 4, AFTER_C);
    assert_eq!(l.reason.as_deref(), Some("needs_start"), "now one has");
    fx.assert_clean();
}

/// [`THREE`] and what is in `plugins/`, without B.
fn without_b(fx: &Fx) -> Layering {
    std::fs::remove_file(fx.dir.join("plugins/b.jar")).unwrap();
    how(&build(fx).0)
}

/// The two of a pair may both change, or one of them between two versions. Each new one may do better, but not for ever.
/// Nor does it say anything of the two that one is loaded well by a recipe without the other.
#[test]
fn a_pair_that_wants_one_command_is_tried_in_vain_a_few_times_at_most() {
    let shares = Shares {
        plugins: ["A", "B"],
        start: Some("B"),
        late: Some("A"),
        later: false,
    };
    // Which A and which B a build has.
    type Versions = fn(u32) -> (u32, Option<u32>);
    let in_turn: Versions = |i| (3 + i / 2, Some(1 + i.div_ceil(2)));
    let branches: Versions = |i| (3 + i, Some(1 + i % 2));
    let both: Versions = |i| (3 + i, Some(2 + i));
    let one_without: Versions = |i| (3 + i, (i % 2 == 0).then_some(1));
    for (what, versions, times, layered) in [
        ("in turn", in_turn, 5, 0),
        ("two branches", branches, 3, 0),
        ("both", both, 2, 0),
        ("a recipe without B", one_without, 2, 5),
    ] {
        let (fx, _) = with_base(CloneFrom::Chunks);
        fx.hv.shares.set(Some(shares));
        let mut used = 0;
        let in_vain = |i| {
            let (av, bv) = versions(i);
            put(&fx, "a", av);
            match bv {
                Some(bv) => put(&fx, "b", bv),
                None => std::fs::remove_file(fx.dir.join("plugins/b.jar")).unwrap(),
            }
            let before = counts(&fx).1;
            let b = build(&fx).0;
            let is_used = how(&b).used;
            used += usize::from(is_used);
            let is_one = !is_used && counts(&fx).1 > before;
            // As the daemon does before the next one.
            if let Some(want) = wanted(&b) {
                try_base(&fx, &want).unwrap().unwrap();
            }
            is_one
        };
        let tries: Vec<_> = (0..12).map(in_vain).collect();
        let in_vain = tries.iter().filter(|t| **t).count();
        // The first is for the start that shows whose the command is. Then each of the two is tried twice at most.
        assert!(
            in_vain == times && !tries[6..].contains(&true),
            "{what}: {tries:?}"
        );
        assert_eq!(used, layered, "{what}");
        fx.assert_clean();
    }
}

/// Whatever shows that a late plugin doesn't get on with another one, that is over at once without it.
#[test]
fn a_plugin_is_not_held_back_for_one_that_is_gone() {
    let shares = |start, late| {
        Some(Shares {
            plugins: ["A", "B"],
            start,
            late,
            later: false,
        })
    };
    let held = |fx: &Fx, version| {
        put(fx, "a", version);
        let l = how(&build(fx).0);
        assert_eq!(l.reason.as_deref(), Some("failed_before"), "{l:?}");
    };
    let is_free = |fx: &Fx| {
        let l = without_b(fx);
        assert_eq!(l.reason.as_deref(), Some("no_base"), "{l:?}");
        assert_eq!(l.next_late, ["A"]);
    };
    // The load took something from it.
    let (fx, _) = with_base(CloneFrom::Chunks);
    fx.hv
        .load_says
        .set(Some("unlike\tA\tA took the command /x from B\tB\n"));
    let l = how(&build(&fx).0);
    assert_eq!(l.detail.as_deref(), Some("A took the command /x from B"));
    fx.hv.load_says.set(None);
    held(&fx, 4);
    is_free(&fx);

    // Both want one command, which goes to another one than at a start.
    let (fx, _) = with_base(CloneFrom::Chunks);
    went(&fx, shares(Some("B"), Some("B")), 3);
    assert_eq!(went(&fx, shares(Some("B"), Some("A")), 4).1, "needs_start");
    held(&fx, 5);
    is_free(&fx);

    // No start says whose it is. That is of one version of A alone.
    let (fx, _) = with_base(CloneFrom::Chunks);
    assert_eq!(went(&fx, shares(None, Some("A")), 3).1, "needs_start");
    held_again(&fx);
    is_free(&fx);

    // Nothing shows a command that a start had.
    let (fx, _) = with_base(CloneFrom::Chunks);
    went(&fx, shares(Some("B"), Some("B")), 3);
    assert_eq!(went(&fx, shares(Some(""), None), 4).1, "needs_start");
    held(&fx, 5);
    is_free(&fx);
}

/// The same versions once more.
fn held_again(fx: &Fx) {
    let l = how(&build_again(fx, &BuildOptions::default()).0);
    assert_eq!(l.reason.as_deref(), Some("failed_before"), "{l:?}");
}

/// One in the base that takes a late plugin's command away as its server starts to tick has done so before the late
/// one came: then this has the command, and says nothing of it. Where the new version doesn't have it any more nothing is
/// said either, and the next start shows that that was why.
#[test]
fn a_command_that_a_late_plugin_had_after_a_start_is_not_lost_unseen() {
    let shares = |start, late| Shares {
        plugins: ["A", "B"],
        start,
        late,
        later: false,
    };
    let (fx, base) = with_base(CloneFrom::Chunks);
    let layered = (1, String::new(), String::new());
    let given = |to| {
        needs_start(&format!(
            "a start gives the command /x of A and B to {to}, and nothing shows that here"
        ))
    };
    let both = Some(shares(Some("B"), Some("B")));
    went(&fx, both, 3);
    assert_eq!(went(&fx, both, 4), layered);
    // Another version of A, without the command.
    assert_eq!(went(&fx, None, 5), given("B"));
    assert_eq!(went(&fx, None, 6), layered, "the last start said nothing of it");
    assert_eq!(went(&fx, None, 7), layered);

    // Nor where others have it still, which the load has no part in.
    went(&fx, both, 8);
    let others = Some(Shares {
        plugins: ["B", "C"],
        ..shares(Some("B"), None)
    });
    assert_eq!(went(&fx, others, 9), given("B"));
    assert_eq!(went(&fx, others, 10), layered, "A had no part in that");
    let l = how(&build(&fx).0);
    assert_eq!(l.base, Some(base.id));

    // One that B takes it from after each start, as the one after the next build shows. No other version of A would
    // come any further, so none is tried.
    went(&fx, both, 11);
    let gone = Some(shares(Some(""), None));
    assert_eq!(went(&fx, gone, 12), given("B"));
    for version in [13, 14] {
        let (tries, reason, detail) = went(&fx, gone, version);
        assert_eq!((tries, reason.as_str()), (0, "failed_before"), "{detail}");
        assert!(
            detail.contains("a start gives the command /x of A and B to B"),
            "{detail}"
        );
    }
    // It is in the next base, and builds are layered again.
    put(&fx, "c", 2);
    let want = wanted(&build(&fx).0).unwrap();
    assert_eq!(want.without, ["C"]);
    let with_a = try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "c", 3);
    let l = how(&build(&fx).0);
    assert_eq!((l.base, l.late), (Some(with_a.id), vec!["C".to_owned()]));
    fx.assert_clean();
}

/// How a build goes whose plugin A has work running from the look `works.0` at it on, until the look `works.1`: the
/// problems it says, first to last, and how often it waited for A.
fn at_work(fx: &Fx, recipe: &str, version: u32, works: (usize, usize)) -> (Vec<String>, usize) {
    fx.hv.works.set(works);
    put(fx, "a", version);
    let (r, events) = try_build(fx, recipe, &BuildOptions::default());
    let l = how(&r.unwrap());
    assert!(l.used, "{l:?}");
    let is_said = l.problems.iter().any(|p| p == UNWAITED);
    assert_eq!(l.unwaited, if is_said { vec!["A"] } else { vec![] });
    let waits = |m: &&String| m.contains("waiting for A: it has work running");
    (l.problems, events.iter().filter(waits).count())
}

const FOR_EVER: (usize, usize) = (0, usize::MAX);
const NO_DATABASE: &str = "[A] no database";
const AT_WORK: &str = "A had work running when the snapshot was made";
const UNWAITED: &str = "A had work running when the snapshot was made. Nobody waited for A, whose work had no end the \
                        last time";

/// A snapshot of it at work would have half of what it does. One that is never done is said to be, before all else.
#[test]
fn a_late_plugin_that_is_at_work_is_waited_for() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    let at_work = |version, works| at_work(&fx, THREE, version, works);
    let none = vec![NO_DATABASE.to_owned()];
    let one = |what: &str| vec![what.to_owned(), NO_DATABASE.to_owned()];
    assert_eq!(at_work(3, (0, 0)), (none.clone(), 0));
    // B is in the base, and was at work after its own start as well.
    assert_eq!(at_work(4, (0, 3)), (none.clone(), 1));
    // It begins once nobody waits any more, which says nothing of how long it takes.
    assert_eq!(at_work(5, (1, usize::MAX)), (one(AT_WORK), 0));
    assert_eq!(at_work(6, FOR_EVER), (one(AT_WORK), 1));

    // The next version is done after a while, and that is in the snapshot.
    assert_eq!(at_work(7, (0, 3)), (none.clone(), 1));
    // So one that isn't is the first again, and only of the second in a row is it the plugin's nature.
    assert_eq!(at_work(8, FOR_EVER), (one(AT_WORK), 1));
    assert_eq!(at_work(9, FOR_EVER), (one(AT_WORK), 1));
    assert_eq!(at_work(10, FOR_EVER), (one(UNWAITED), 0));
    // Whoever reads that can have it waited for.
    let force = BuildOptions {
        force: true,
        ..Default::default()
    };
    fx.hv.works.set((0, 3));
    let (r, events) = try_build(&fx, THREE, &force);
    assert_eq!(how(&r.unwrap()).problems, none);
    assert!(events.iter().any(|m| m.contains("waiting for A")), "{events:?}");
    // What has an end before the snapshot is made has one, whether anybody waited for it or not.
    assert_eq!(at_work(11, FOR_EVER), (one(AT_WORK), 1));
    assert_eq!(at_work(12, FOR_EVER), (one(AT_WORK), 1));
    assert_eq!(at_work(13, (0, 1)), (none.clone(), 0));
    assert_eq!(at_work(14, (0, 3)), (none, 1));
    fx.assert_clean();
}

/// Another recipe of the same server has a long warmup, after which one look has to do.
#[test]
fn a_build_that_hardly_waited_for_a_plugin_says_nothing_of_its_work() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    let late = r#"{ line = "late", expect = "late", timeout = "5s" }, "#;
    let slow = format!("warmup = [ {}", late.repeat(4));
    let long = THREE.replace("warmup = [ ", &slow);
    let one = vec![AT_WORK.to_owned(), NO_DATABASE.to_owned()];
    assert_eq!(at_work(&fx, &long, 3, FOR_EVER), (one.clone(), 0));
    assert_eq!(
        at_work(&fx, THREE, 3, FOR_EVER),
        (one, 1),
        "it was taken for endless"
    );
    let (problems, waits) = at_work(&fx, &long.replace("5s", "6s"), 3, FOR_EVER);
    assert_eq!(
        (problems[0].as_str(), waits),
        (UNWAITED, 0),
        "whichever recipe asks"
    );
    fx.assert_clean();
}

/// With no visit nothing else takes the time that a late plugin gets.
#[test]
fn without_a_visit_a_layered_build_settles_for_longer_than_its_recipe_says() {
    let recipe = bare().replace("prep = false", "prep = false\nwarmup_join = false");
    let fx = three(CloneFrom::Chunks);
    let build = || try_build(&fx, &recipe, &BuildOptions::default()).0.unwrap();
    build();
    put(&fx, "a", 2);
    try_base(&fx, &wanted(&build()).unwrap()).unwrap().unwrap();
    put(&fx, "a", 3);
    let b = build();
    assert!(how(&b).used && !b.manifest.stats.contains_key("warmup_join_ms"));
    // 50 ms less what the load itself and the look at the server take of it.
    let ms = b.manifest.stats["settle_ms"].as_f64().unwrap();
    assert!((30.0..500.0).contains(&ms), "{ms}");
}

/// Each version of A is as bad as the one before it: the next isn't even tried, and one that does is as good
/// as if there had been none.
#[test]
fn a_plugin_that_fails_in_each_new_version_is_left_out_until_it_works() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    fx.hv.load_says.set(Some("failed\tA did not enable: no\n"));
    let reasons = [3, 4, 5].map(|v| {
        put(&fx, "a", v);
        how(&build(&fx).0).reason.unwrap()
    });
    assert_eq!(reasons, ["load_failed", "load_failed", "failed_before"]);
    fx.hv.load_says.set(None);
    let force = BuildOptions {
        force: true,
        ..Default::default()
    };
    assert!(how(&try_build(&fx, THREE, &force).0.unwrap()).used);
    put(&fx, "a", 6);
    assert!(how(&build(&fx).0).used);
}

/// Whether it is after the next start too, beside another version of A, only that start shows.
#[test]
fn as_long_as_a_plugin_is_off_after_a_start_every_build_is_whole() {
    let fx = three(CloneFrom::Chunks);
    fx.hv.off.set(Some("B"));
    build(&fx);
    put(&fx, "a", 2);
    let (b, events) = build(&fx);
    let l = how(&b);
    let why = "B was off after the last start, and only another one shows whether it still is";
    assert_eq!(
        (l.reason.as_deref(), l.detail.as_deref()),
        (Some("plugin_off"), Some(why))
    );
    assert!(events.contains(&format!("whole build: {why}")) && wanted(&b).is_none());
    // It was a mistake of A's. One start shows that it is over, and the next build is as any other.
    fx.hv.off.set(None);
    put(&fx, "a", 3);
    assert_eq!(how(&build(&fx).0).reason.as_deref(), Some("plugin_off"));
    put(&fx, "a", 4);
    let want = wanted(&build(&fx).0).unwrap();
    assert_eq!(want.without, ["A"]);
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 5);
    assert!(how(&build(&fx).0).used);

    // Of A itself nobody knows before a whole build has tried that version.
    fx.hv.off.set(Some("A"));
    put(&fx, "a", 6);
    let b = build(&fx).0;
    assert_eq!(how(&b).reason.as_deref(), Some("load_failed"));
    assert!(wanted(&b).is_none(), "no base has one that is off");
    let clones = counts(&fx).1;
    let l = how(&build_again(&fx, &BuildOptions::default()).0);
    assert_eq!((l.reason.as_deref(), counts(&fx).1), (Some("plugin_off"), clones));
    // That isn't held against the next.
    fx.hv.off.set(None);
    put(&fx, "a", 7);
    assert!(how(&build(&fx).0).used);
}

/// Each build would make a base in vain, or restore one.
#[test]
fn a_server_that_takes_no_plugins_once_it_runs_gets_no_base() {
    let fx = three(CloneFrom::Chunks);
    fx.hv.load_says.set(Some("unable\tit has no CraftServer\n"));
    build(&fx);
    put(&fx, "a", 2);
    let (b, events) = build(&fx);
    let l = how(&b);
    let why = "this server takes no plugins once it runs: it has no CraftServer";
    assert_eq!(
        (l.reason.as_deref(), l.detail.as_deref()),
        (Some("server_type"), Some(why))
    );
    assert!(wanted(&b).is_none() && !events.iter().any(|m| m.contains("whole build")));

    // A start that shows it after the build has said that there is no base yet.
    let fx = three(CloneFrom::Chunks);
    build(&fx);
    put(&fx, "a", 2);
    fx.hv.load_says.set(Some("unable\tit has no CraftServer\n"));
    let l = how(&build(&fx).0);
    assert_eq!(l.detail.as_deref(), Some("there is no snapshot without A yet"));
    assert!(l.next_late.is_empty(), "none is made");

    // One that a build wanted before anybody knew.
    let fx = three(CloneFrom::Chunks);
    build(&fx);
    put(&fx, "a", 2);
    let want = wanted(&build(&fx).0).unwrap();
    fx.hv.load_says.set(Some("unable\tit has no CraftServer\n"));
    try_base(&fx, &want).unwrap_err();
    put(&fx, "a", 3);
    assert_eq!(how(&build(&fx).0).reason.as_deref(), Some("server_type"));
}

/// Somebody asked for it to be whole, and for no more: the snapshot that is there is.
#[test]
fn a_cached_snapshot_is_rebuilt_as_it_was_last_asked_for() {
    let fx = three(CloneFrom::Chunks);
    let first = build(&fx).0;
    let whole = THREE.replace("prep = false", "prep = false\nlayers = false");
    let again = try_build(&fx, &whole, &BuildOptions::default()).0.unwrap();
    assert!(again.cached && again.manifest.id == first.manifest.id);
    let m = snapshots::load(&fx.store, &first.manifest.id).unwrap();
    assert!(layering(&m).unwrap().is_disabled() && how(&again).is_disabled());
    // And back.
    let (third, _) = build(&fx);
    assert!(third.cached && third.manifest.id == first.manifest.id);
    let m = snapshots::load(&fx.store, &first.manifest.id).unwrap();
    assert!(layering(&m).is_none(), "nobody asks for it to be whole any more");

    // Somebody writes to its manifest while the build has read it already: a push, or a restore's conversion.
    let id = &first.manifest.id;
    let alone = crate::fsx::lock_file(&snapshots::tier_lock_path(&fx.store, id)).unwrap();
    let mut tiers = m;
    let writer = {
        let store = fx.store.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            tiers.stats.insert("marker".into(), json!(1));
            snapshots::write_manifest(&store, &tiers).unwrap();
            drop(alone);
        })
    };
    let again = try_build(&fx, &whole, &BuildOptions::default()).0.unwrap();
    writer.join().unwrap();
    assert!(again.cached && how(&again).is_disabled());
    let m = snapshots::load(&fx.store, id).unwrap();
    assert!(layering(&m).unwrap().is_disabled() && m.stats.contains_key("marker"));
}

/// It got into the running server. What went wrong is a line of the recipe's.
#[test]
fn a_warmup_that_fails_says_so() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    let recipe = THREE
        .replace("successfully created", "never said")
        .replace("5s", "300ms");
    let (r, events) = try_build(&fx, &recipe, &BuildOptions::default());
    r.unwrap_err();
    let why = "whole build: the warmup failed in a running server that had just got A: ";
    assert!(events.iter().any(|m| m.starts_with(why)), "{events:?}");
}

/// What a snapshot of `fx` says of its warmup join.
fn unjoined(b: &Built) -> Option<String> {
    warmup_join::said(&b.manifest).problem
}

/// The same for a tool.
fn in_short(b: &Built) -> [String; 2] {
    let said = warmup_join::said(&b.manifest);
    [said.reason, said.detail].map(Option::unwrap)
}

/// A plugin that came late may be what turns the player away, so the first build that this happens to is whole. If
/// the player can't join that one either, no build after it is whole for that. Each tries, and has the visit as soon as
/// the server lets the player in.
#[test]
fn a_server_that_turns_the_player_away_is_still_built_in_layers() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    *fx.hv.game.borrow_mut() = kicks("no");
    let (b, events) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("warmup_failed"), "{events:?}");
    assert!(unjoined(&b).unwrap().starts_with("the warmup join failed, so"));
    // The build went on, so there is nothing to do for that.
    let detail = how(&b).detail.unwrap();
    assert!(detail.ends_with("disconnected during login: no"), "{detail}");
    // Of the same plugins, and of others.
    for v in [3, 4, 5] {
        put(&fx, "a", v);
        let (b, events) = build_again(&fx, &BuildOptions::default());
        assert!(how(&b).used, "{events:?}");
        let why = unjoined(&b).unwrap();
        assert!(
            why.starts_with("the warmup join failed, so") && why.contains("login: no"),
            "{why}"
        );
        assert_eq!(in_short(&b), ["failed", "disconnected during login: no"]);
        assert!(events.contains(&why));
        assert!(b.manifest.stats["settle_ms"].as_f64().unwrap() >= 20.0);
    }

    // The recipe asks for it: no build goes without.
    let asks = asks_for_the_join(THREE);
    let clones = counts(&fx).1;
    let (r, events) = try_build(&fx, &asks, &BuildOptions::default());
    r.unwrap_err();
    assert_eq!(counts(&fx).1, clones + 1, "{events:?}");

    // A repaired plugin, or another recipe of this server that has none like that. The first is still there.
    for (game, is_joined) in [(Script::default(), true), (kicks("no"), false)] {
        *fx.hv.game.borrow_mut() = game;
        let (b, events) = build_again(&fx, &BuildOptions::default());
        assert!(how(&b).used, "{events:?}");
        assert_eq!(unjoined(&b).is_none(), is_joined);
        assert_eq!(b.manifest.stats.contains_key("warmup_join_ms"), is_joined);
    }
    fx.assert_clean();
}

/// Where a visit that fails costs another start of the server, the builds after a whole one don't even try, until a
/// whole one has it.
#[test]
fn a_visit_that_costs_a_start_is_not_tried_in_layers_for_a_while() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    fx.hv.on_leaving.set(None);
    let (b, events) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("warmup_failed"), "{events:?}");
    let goes_without = |v| {
        put(&fx, "a", v);
        let (b, events) = build_again(&fx, &BuildOptions::default());
        assert!(how(&b).used, "{events:?}");
        assert!(
            events.iter().all(|m| !m.starts_with("warmup join as")),
            "{events:?}"
        );
        let why = unjoined(&b).unwrap();
        assert!(
            why.starts_with("there was no warmup join, as it failed in") && why.contains("left the game"),
            "{why}"
        );
        let [reason, detail] = in_short(&b);
        assert_eq!(reason, "failed_before");
        assert!(detail.starts_with("Paper didn't log"), "{detail}");
        assert!(events.contains(&why));
        assert!(b.manifest.stats["settle_ms"].as_f64().unwrap() >= 20.0);
    };
    goes_without(4);
    // A base is made the same way, and nobody minds.
    put(&fx, "b", 2);
    let want = wanted(&build(&fx).0).unwrap();
    let base = try_base_and(&fx, &want, &mut |_| ()).unwrap();
    assert!(base.is_some());
    put(&fx, "b", 1);

    fx.hv.on_leaving.set(Some(LEFT));
    goes_without(5);
    // This one is whole, as there is no base with this C.
    put(&fx, "c", 2);
    let (b, _) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("no_base"));
    assert!(unjoined(&b).is_none());
    put(&fx, "c", 1);
    put(&fx, "a", 6);
    let (b, events) = build(&fx);
    assert!(how(&b).used, "{events:?}");
    assert!(unjoined(&b).is_none() && b.manifest.stats.contains_key("warmup_join_ms"));

    // `--force` has it tried again too.
    fx.hv.on_leaving.set(None);
    put(&fx, "a", 7);
    assert_eq!(how(&build(&fx).0).reason.as_deref(), Some("warmup_failed"));
    fx.hv.on_leaving.set(Some(LEFT));
    goes_without(8);
    let force = BuildOptions {
        force: true,
        ..Default::default()
    };
    let (b, _) = build_again(&fx, &force);
    assert!(how(&b).used && unjoined(&b).is_none());
    fx.assert_clean();
}

/// The whole build's visit fails at once, and cost no more than that. A layered one's does each time.
#[test]
fn a_visit_that_only_costs_a_layered_build_is_not_tried_there_either() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    *fx.hv.game.borrow_mut() = kicks("no");
    fx.hv.late_game.replace(Some(Script {
        online: true,
        ..Script::default()
    }));
    assert_eq!(how(&build(&fx).0).reason.as_deref(), Some("warmup_failed"));
    let (b, events) = build_again(&fx, &BuildOptions::default());
    assert!(how(&b).used, "{events:?}");
    assert!(
        events.iter().all(|m| !m.starts_with("warmup join as")),
        "{events:?}"
    );
}

/// The recipe only lost a plugin, so there is none that could be blamed.
#[test]
fn a_visit_that_fails_where_no_plugin_was_loaded_is_no_plugins_doing() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    std::fs::remove_file(fx.dir.join("plugins/a.jar")).unwrap();
    fx.hv.late_game.replace(Some(kicks("no")));
    let (b, events) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("snapshot_failed"), "{events:?}");
    assert!(unjoined(&b).is_none());
}

/// Its next version is tried, and no build goes without the visit for it.
#[test]
fn a_late_plugin_that_turns_the_player_away_is_told_from_a_server_that_does() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    // Only servers that A is loaded into turn the player away.
    fx.hv.late_game.replace(Some(kicks("no")));
    let (b, _) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("warmup_failed"));
    assert!(unjoined(&b).is_none() && b.manifest.stats.contains_key("warmup_join_ms"));
    let (b, _) = build_again(&fx, &BuildOptions::default());
    assert_eq!(how(&b).reason.as_deref(), Some("failed_before"));
    assert!(unjoined(&b).is_none());
    fx.hv.late_game.replace(None);
    put(&fx, "a", 4);
    let (b, _) = build(&fx);
    assert!(how(&b).used && unjoined(&b).is_none());
}

/// A base for a recipe without warmup lines has the visit, if it can be had.
#[test]
fn a_base_of_a_server_that_no_player_can_join_is_made_without_one() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    fx.hv.on_leaving.set(None);
    let build = |recipe: &str| try_build(&fx, recipe, &BuildOptions::default()).0.unwrap();
    let b = build(&bare());
    assert!(unjoined(&b).is_some());
    let mut events = Vec::new();
    let base = try_base_and(&fx, &wanted(&b).unwrap(), &mut |m| events.push(m.to_owned()));
    assert!(!BaseOf::read(&base.unwrap().unwrap()).unwrap().at_ready);
    assert!(
        events.iter().all(|m| !m.starts_with("warmup join as")),
        "{events:?}"
    );
}

/// The server had too little memory, or a full heap. A plugin that came late may be what fails then, but another one
/// would as well, and a base with it in it would have no more room for the next.
#[test]
fn a_server_that_lacks_memory_blames_no_plugin() {
    let failed = "failed\tA did not enable: no\n";
    let hint = "set a larger `memory_mib` under [vm] in propel.toml";
    let killed = "the server ran out of memory: it has 1024 MiB\nthe JVM exited with 137";
    let unlike = "unlike\tA\tA makes land\n";
    for (console, says, reason, detail) in [
        (
            killed,
            Some(failed),
            "short_of_memory",
            "boot failed: the server ran out of memory: it has 1024 MiB; ",
        ),
        (
            "the server is short of memory",
            Some(failed),
            "short_of_memory",
            "(the server was short of memory before that; ",
        ),
        (
            "the server logged that its Java heap (-Xmx480M) is full",
            Some(failed),
            "short_of_memory",
            "(its Java heap (-Xmx480M) was full before that; ",
        ),
        // It got through that, or fails for a reason of its own.
        (
            "the server is short of memory\nthe server is up",
            Some(failed),
            "load_failed",
            "A did not enable: no",
        ),
        (
            "the server is short of memory",
            Some(unlike),
            "needs_start",
            "A makes land",
        ),
        ("the server is short of memory", None, "", ""),
        // It got through that, and A went off later.
        (
            "the server is short of memory",
            Some("later"),
            "load_failed",
            "A was off before the snapshot (the server was short of memory before that; ",
        ),
    ] {
        let (fx, _) = with_base(CloneFrom::Chunks);
        let goes_off = says == Some("later");
        fx.hv.off_late.set(goes_off.then_some("A"));
        fx.hv.load_says.set(says.filter(|_| !goes_off));
        fx.hv.says.set(["", console]);
        let (b, events) = build(&fx);
        assert_eq!(
            how(&b).reason.as_deref().unwrap_or_default(),
            reason,
            "{console}: {events:?}"
        );
        let said = how(&b).detail.unwrap_or_default();
        assert!(said.contains(detail), "{said}");
        assert_eq!(
            how(&b).lacked_memory,
            said.contains("a larger `memory_mib`"),
            "{said}"
        );
        if reason != "short_of_memory" {
            continue;
        }
        assert!(
            said.starts_with("a running server has too little memory for A: ") && said.contains(hint),
            "{said}"
        );
        // It isn't tried again at once, and no other version of A or base is.
        fx.hv.load_says.set(None);
        fx.hv.says.set([""; 2]);
        put(&fx, "a", 4);
        let (b, _) = build(&fx);
        assert_eq!(how(&b).reason.as_deref(), Some("base_not_made"));
        let said = how(&b).detail.unwrap();
        assert!(
            said.starts_with("there is no snapshot without A: ") && said.contains(hint),
            "{said}"
        );
        assert!(how(&b).lacked_memory && wanted(&b).is_none());
        fx.assert_clean();
    }
}

/// Its JVM has other flags than one with more memory, and what is loaded into it runs in that JVM.
#[test]
fn a_base_of_a_small_server_is_a_small_one_of_this_runtime() {
    let mut fx = three(CloneFrom::Chunks);
    let small = format!("{THREE}[vm]\nmemory_mib = 1024\n");
    let build = |fx: &Fx| try_build(fx, &small, &BuildOptions::default()).0.unwrap();
    build(&fx);
    put(&fx, "a", 2);
    let whole = build(&fx);
    let base = try_base(&fx, &wanted(&whole).unwrap()).unwrap().unwrap();
    put(&fx, "a", 3);
    let layered = build(&fx);
    assert_eq!(how(&layered).base.as_ref(), Some(&base.id));
    let flags = &whole.manifest.guest.java_args;
    assert!(
        flags.contains(&"-XX:+UseCompactObjectHeaders".into()),
        "{flags:?}"
    );
    for m in [&base, &layered.manifest] {
        assert_eq!((&m.guest.java_args, m.fingerprint.memory_mib), (flags, 1024));
    }
    assert_eq!(fx.calls().clones.last().unwrap().mem_mib, 1024);

    // Another version of the runtime restores none of it, and makes its own.
    fx.host.vmm.version = "9.9.9".into();
    put(&fx, "a", 4);
    let b = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("no_base"));
    let anew = try_base(&fx, &wanted(&b).unwrap()).unwrap().unwrap();
    put(&fx, "a", 5);
    assert_eq!(how(&build(&fx)).base, Some(anew.id));
}

#[test]
fn a_base_whose_server_lacks_memory_says_so_and_is_not_wanted_again() {
    let short = "the server is short of memory";
    let killed = "the server ran out of memory: it has 1024 MiB\nthe JVM exited with 137";
    for (console, fail, why) in [
        // It would get no further with more time either.
        (
            short,
            Fail::Boot,
            "not ready in time (the server was short of memory before that; ",
        ),
        // The JVM answers nobody in its `prep`.
        (
            killed,
            Fail::None,
            "the server ran out of memory: it has 1024 MiB; ",
        ),
    ] {
        let fx = three(CloneFrom::Chunks);
        let prep = THREE.replace("prep = false", "prep = true");
        let build = || try_build(&fx, &prep, &BuildOptions::default()).0.unwrap();
        fx.hv.collects.set(true);
        build();
        put(&fx, "a", 2);
        let want = wanted(&build()).unwrap();
        fx.hv.collects.set(false);
        fx.hv.fail.set(fail);
        fx.hv.says.set([console, ""]);
        let e = try_base(&fx, &want).unwrap_err();
        let said = e.to_string();
        assert_eq!(e.code(), ErrorCode::BootFailed, "{said}");
        assert!(
            said.contains(why) && said.contains("`memory_mib` under [vm]"),
            "{said}"
        );
        fx.assert_clean();

        fx.hv.collects.set(true);
        fx.hv.fail.set(Fail::None);
        fx.hv.says.set([""; 2]);
        put(&fx, "a", 3);
        let b = build();
        assert_eq!(how(&b).reason.as_deref(), Some("base_not_made"));
        let detail = how(&b).detail.unwrap();
        assert!(
            detail.starts_with("there is no snapshot without A: ") && detail.contains(why),
            "{detail}"
        );
        assert!(wanted(&b).is_none());
    }
}

/// The step that it was in only knows that nobody answers any more.
#[test]
fn a_late_plugin_whose_server_exits_is_told_with_the_code() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    fx.hv.says.set(["", "the JVM exited with 3"]);
    let recipe = THREE
        .replace("successfully created", "never said")
        .replace("5s", "300ms");
    let (r, events) = try_build(&fx, &recipe, &BuildOptions::default());
    r.unwrap_err();
    let why = "whole build: the warmup failed in a running server that had just got A: boot failed: the server exited with 3 before the snapshot: ";
    assert!(events.iter().any(|m| m.starts_with(why)), "{events:?}");
}

/// Another recipe of the server has other plugins, and each has its base.
#[test]
fn two_recipes_in_turn_are_layered_both() {
    let fx = three(CloneFrom::Chunks);
    let bare = THREE.replace(
        "plugins = [\"./plugins\"]",
        "plugins = [\"./plugins/a.jar\", \"./plugins/c.jar\"]",
    );
    let recipes = [THREE, bare.as_str()];
    let build = |recipe: &str| try_build(&fx, recipe, &BuildOptions::default()).0.unwrap();
    recipes.iter().for_each(|r| drop(build(r)));
    put(&fx, "a", 2);
    for r in recipes {
        let want = wanted(&build(r)).unwrap();
        assert_eq!(want.without, ["A"]);
        try_base(&fx, &want).unwrap().unwrap();
    }
    for v in 3..6 {
        put(&fx, "a", v);
        for r in recipes {
            let b = build(r);
            assert_eq!((how(&b).late, wanted(&b)), (vec!["A".to_owned()], None), "{v}");
        }
    }
    // One that lacks B does for a change of that as well.
    put(&fx, "b", 2);
    assert_eq!(how(&build(THREE)).late, ["A", "B"]);
    // Each wants its own, whatever the other one wants meanwhile.
    put(&fx, "c", 2);
    let wishes = recipes.map(|r| build(r).bases.unwrap());
    let first = wishes[0].base.clone().unwrap();
    assert!(wishes[0].is_instead_of(&first) && !wishes[1].is_instead_of(&first));
}

/// No base keeps anybody from their room, not even whoever would have used it.
#[test]
fn a_base_stays_while_a_build_has_it_and_not_a_moment_longer() {
    let (fx, base) = with_base(CloneFrom::Chunks);
    let h = http(online());
    let now = Timestamp::now();
    let drops = || {
        let short_of = Some(crate::daemon::keeper::Resource::Disk);
        snapshots::drop_a_base(&fx.store, &[], None, now, short_of, &snapshots::hot::PlainDirs)
    };
    let recipe = fx.recipe(THREE);
    let build_and = |seen: &mut dyn FnMut(&str)| {
        let input = BuildInput {
            recipe: &recipe,
            dir: &fx.dir,
            origin: Some("proj/propel.toml"),
            lock: None,
            inputs: None,
        };
        let b = fx.builder(&h, None);
        b.build(input, &BuildOptions::default(), &mut |_, m| seen(&m))
            .unwrap()
    };
    let mut tries = 0;
    let b = build_and(&mut |m| {
        if ["loading A into it", "pause + snapshot/create"].contains(&m) {
            tries += 1;
            assert_eq!(drops(), None, "{m}");
        }
    });
    assert_eq!((how(&b).base, tries), (Some(base.id.clone()), 2));

    put(&fx, "a", 4);
    let b = build_and(&mut |m| {
        if m.starts_with("restoring base") {
            assert_eq!(drops(), Some(base.id.clone()));
        }
    });
    let l = how(&b);
    assert_eq!(l.reason.as_deref(), Some("no_room"));
    assert!(l.detail.unwrap().ends_with("it was removed meanwhile"));
    assert_eq!(wanted(&b).unwrap().without, ["A"]);
    fx.assert_clean();
}

/// Nothing of a base is in RAM, so where the host has no more 2 MiB pages it neither needs any nor goes for them. Only
/// the snapshot that is made from it is in small ones then.
#[cfg(target_os = "linux")]
#[test]
fn a_layered_build_whose_2_mib_pages_cant_be_made_is_in_small_ones_and_its_base_stays() {
    use crate::backing::BackingDecision;
    use propel_proto::api::MemoryBacking::{Hugetlb2m, Uffd4k};
    let mut fx = three(CloneFrom::Chunks);
    fx.hot_kind = HotKind::Hugetlbfs;
    fx.backing = BackingDecision {
        fallback: Some(Uffd4k),
        ..BackingDecision::only(Hugetlb2m, "")
    };
    build(&fx);
    put(&fx, "a", 2);
    let (b, _) = build(&fx);
    fx.pool.in_pieces.set(true);
    let hot_files = || fx.pool.created.borrow().len();
    let before = hot_files();
    let base = try_base(&fx, &wanted(&b).unwrap()).unwrap().unwrap();
    assert_eq!((hot_files(), &base.artifacts.mem.tiers.hot), (before, &None));

    put(&fx, "a", 3);
    let (b, events) = build(&fx);
    assert_eq!(how(&b).base.as_ref(), Some(&base.id), "{events:?}");
    let hot = b.manifest.artifacts.mem.tiers.hot.as_ref().unwrap();
    assert_eq!((hot_files(), &hot.kind), (before + 1, &HotKind::Tmpfs));
    let says = |what: &str| events.iter().any(|m| m.contains(what));
    assert!(says(crate::backing::IN_SMALL_PAGES), "{events:?}");
    assert!(snapshots::load(&fx.store, &base.id).is_ok());
    fx.assert_clean();
}

/// Where no bake would have had a network either, there is nothing that the plugins lack.
#[test]
fn a_plugin_without_a_network_is_only_told_from_one_that_would_have_had_it() {
    let recipe = THREE.replace("prep = false", "prep = false\nbake = false");
    let build = |fx: &Fx| try_build(fx, &recipe, &BuildOptions::default()).0.unwrap();
    let fx = three(CloneFrom::Chunks);
    build(&fx);
    put(&fx, "a", 2);
    let want = wanted(&build(&fx)).unwrap();
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 3);
    fx.hv
        .load_logs
        .set(Some("java.net.ConnectException: Network is unreachable"));
    assert!(how(&build(&fx)).used);
}

/// What the base logged was never looked at for whoever builds with `--fail-on-log`, as it was made for
/// everybody.
#[test]
fn a_base_whose_log_a_build_forbids_is_no_way_round_it() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    let opts = BuildOptions {
        fail_on_log: vec![r"Done \(".into()],
        ..Default::default()
    };
    let before = counts(&fx);
    let (r, events) = try_build(&fx, THREE, &opts);
    // Which looks at its own server's.
    let l = how(&r.unwrap());
    assert_eq!(
        (l.used, l.reason.as_deref()),
        (false, Some("base_failed")),
        "{events:?}"
    );
    assert!(l.detail.unwrap().contains("can't be used: the server logged: "));
    // It is seen before anything is loaded, and no other base of that recipe would do.
    assert_eq!(counts(&fx), (before.0 + 1, before.1 + 1, before.2));
    let l = how(&build_again(&fx, &opts).0);
    assert_eq!(l.reason.as_deref(), Some("base_not_made"));
    assert_eq!(counts(&fx), (before.0 + 2, before.1 + 1, before.2));
    // Whoever doesn't mind that line has nothing to do with this.
    assert!(how(&build_again(&fx, &BuildOptions::default()).0).used);
}

#[test]
fn a_failure_of_both_is_the_whole_builds_and_says_nothing_of_the_plugins() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    fx.hv.load_says.set(Some("refused\tno\n"));
    fx.hv.fail.set(Fail::Boot);
    let (r, _) = try_build(&fx, THREE, &BuildOptions::default());
    assert!(r.unwrap_err().to_string().contains("not ready in time"));
    fx.hv.fail.set(Fail::None);
    fx.hv.load_says.set(None);
    assert!(how(&build(&fx).0).used);
}

#[test]
fn neither_a_cancel_nor_a_full_host_is_worth_a_whole_build() {
    let (fx, _) = with_base(CloneFrom::Chunks);
    let boots = counts(&fx).0;
    fx.pool.refuse_room.set(true);
    fx.pool.allocates.set(None);
    let (r, _) = try_build(&fx, THREE, &BuildOptions::default());
    assert_eq!(r.unwrap_err().code(), ErrorCode::CapacityExhausted);
    fx.pool.refuse_room.set(false);
    fx.pool.allocates.set(Some(true));

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let h = http(online());
    let recipe = fx.recipe(THREE);
    let input = BuildInput {
        recipe: &recipe,
        dir: &fx.dir,
        origin: Some("proj/propel.toml"),
        lock: None,
        inputs: None,
    };
    let r = crate::boot::with_cancel(cancel.clone(), || {
        fx.builder(&h, None)
            .build(input, &BuildOptions::default(), &mut |_, m| {
                if m.starts_with("loading") {
                    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            })
    });
    assert!(r.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(counts(&fx).0, boots);
    fx.assert_clean();
    assert!(how(&build(&fx).0).used, "neither says anything of the plugins");
}

/// The kernel ends a build's VM before any server when the machine's memory runs out, whatever that does just then.
/// None is left for a whole build, and neither a plugin nor the base has a part in it.
#[test]
fn a_vm_that_was_ended_for_want_of_memory_is_nobodys_fault() {
    let (fx, base) = with_base(CloneFrom::Chunks);
    let ends_with = |fail, says| {
        fx.hv.fail.set(fail);
        fx.hv.load_says.set(says);
        fx.hv.out_of_memory.set(true);
        let (boots, clones, _) = counts(&fx);
        let (r, events) = try_build(&fx, THREE, &BuildOptions::default());
        assert!(!events.iter().any(|m| m.contains("whole build")), "{events:?}");
        assert_eq!((counts(&fx).0, counts(&fx).1), (boots, clones + 1));
        fx.assert_clean();
        fx.hv.fail.set(Fail::None);
        fx.hv.load_says.set(None);
        fx.hv.out_of_memory.set(false);
        r.unwrap_err().to_string()
    };
    for (fail, says, error) in [
        (Fail::Restore, None, "snapshot/load: 400 boom"),
        (Fail::None, Some("refused\tno\n"), "no"),
        (Fail::MemoryAtLoad, None, "chunk 7"),
        (Fail::PauseClone, None, "pause: 400 boom"),
    ] {
        let e = ends_with(fail, says);
        assert!(e.contains(error), "{e}");
    }
    let (b, _) = build(&fx);
    assert_eq!(how(&b).base, Some(base.id), "nothing of that is remembered");

    // Nor of the VM that was to become a base.
    std::fs::remove_dir_all(fx.store.snapshot_dir(how(&b).base.as_ref().unwrap())).unwrap();
    put(&fx, "a", 4);
    let want = wanted(&build(&fx).0).unwrap();
    fx.hv.fail.set(Fail::Pause);
    fx.hv.out_of_memory.set(true);
    try_base(&fx, &want).unwrap_err();
    fx.hv.fail.set(Fail::None);
    fx.hv.out_of_memory.set(false);
    put(&fx, "a", 5);
    let (b, _) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("no_base"));
    try_base(&fx, &wanted(&b).unwrap()).unwrap().unwrap();
}

/// A base's memory is loaded into RAM that is all the VM's, so others are let in as beside a whole build.
#[test]
fn a_layered_build_holds_the_room_of_a_whole_one() {
    use crate::instance::Reservation;
    let (fx, _) = with_base(CloneFrom::Chunks);
    let held = |recipe: &str, used| {
        fx.pool.fills.lock().unwrap().clear();
        let (b, _) = try_build(&fx, recipe, &BuildOptions::default());
        assert_eq!(how(&b.unwrap()).used, used);
        let fills = fx.pool.fills.lock().unwrap();
        // Of a whole one's rooms the first is the bake's.
        let vms = fills[fills.len() - 2..].to_vec();
        (fx.pool.rooms.borrow().last().unwrap().clone(), vms)
    };
    let layered = held(THREE, true);
    let whole = THREE.replace("prep = false", "prep = false\nlayers = false");
    assert_eq!(layered, held(&whole, false));
    // Whole until the VM fills it, and again for the hot tier that takes it over.
    let (room, vms) = layered;
    let vm = Reservation::Ram {
        bytes: room[0] << 20,
        fc_pid: Some(1),
    };
    assert_eq!(vms, [Some(vm), None]);
    assert!(
        room.iter().all(|mib| *mib >= 2048) && room.len() == 2,
        "with its dump's: {room:?}"
    );
}

/// What a server's start loads is counted by it ([`crate::room::Loads`]).
#[test]
fn a_layered_snapshot_counts_its_own_memory_and_not_its_bases() {
    use crate::room::Loads;
    use propel_proto::api::{MemoryBacking, Store};
    let (mut fx, base) = with_base(CloneFrom::Chunks);
    assert_eq!(base.artifacts.mem.nonzero_bytes, PAGE);
    // The plugins, and what the server did since, take a page that was empty in the base. Another it never asked for.
    fx.hv.mem[PAGE as usize..].fill(0x7b);
    fx.hv.never_asked_for.set(4096);
    for (v, store) in [(3, Store::Disk), (4, Store::Memory)] {
        put(&fx, "a", v);
        let opts = BuildOptions {
            store,
            ..BuildOptions::default()
        };
        let (b, _) = try_build(&fx, THREE, &opts);
        let m = b.unwrap().manifest;
        assert_eq!(layering(&m).unwrap().base.as_ref(), Some(&base.id));
        assert_eq!(m.artifacts.mem.nonzero_bytes, 2 * PAGE);
        for is_hot in [true, false] {
            let (_, loads) = crate::room::of_restore(MemoryBacking::Uffd4k, is_hot, &m);
            assert_eq!(loads, Loads::Bytes(2 * PAGE));
        }
        assert_eq!(m.stats["never_loaded_bytes"], 4096);
    }
    assert!(!base.stats.contains_key("never_loaded_bytes"));
}

/// The daemon writes other snapshots' disk tiers afterwards. A base that can't be read is of no use.
#[test]
fn a_base_is_there_with_the_memory_that_a_build_reads() {
    let fx = three(CloneFrom::Chunks);
    build(&fx);
    put(&fx, "a", 2);
    let want = wanted(&build(&fx).0).unwrap();
    fx.defer.set(true);
    let mut base = try_base(&fx, &want).unwrap().unwrap();
    assert!(snapshots::disk_ready(&base));
    snapshots::verify_chunks(&fx.store, &base).unwrap();

    // One that lacks it, whatever the reason, isn't waited for: another takes its place.
    snapshots::mark_disk_pending(&mut base);
    snapshots::write_manifest(&fx.store, &base).unwrap();
    put(&fx, "a", 3);
    let (b, _) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("no_base"));
    let other = try_base(&fx, &wanted(&b).unwrap()).unwrap().unwrap();
    assert_ne!(other.id, base.id);

    // Nor is one that somebody took a file from.
    std::fs::remove_file(fx.store.snapshot_dir(&other.id).join(store::MEM_CHUNKS)).unwrap();
    let (b, _) = build_again(&fx, &BuildOptions::default());
    assert_eq!(how(&b).reason.as_deref(), Some("no_base"));
    let other = try_base(&fx, &wanted(&b).unwrap()).unwrap().unwrap();

    // What the first server of it asks for first the next ones have loaded ahead. It is no part of what is
    // made of them, whose memory is another.
    let known = |id: &str| First::read(&fx.store.snapshot_dir(id), crate::uffd::HUGE);
    assert!(known(&other.id).is_unknown());
    for (v, page) in [(4, 7), (5, 9)] {
        fx.hv.asks_first.set(Some(page));
        put(&fx, "a", v);
        let (b, _) = build(&fx);
        assert_eq!(how(&b).base.as_ref(), Some(&other.id));
        assert_eq!(known(&other.id).pages(), [7]);
        assert!(known(&b.manifest.id).is_unknown());
    }
}

/// It is the base that is no good then, and no plugin. Nobody waits for a server that will never answer.
#[test]
fn a_base_whose_memory_is_lost_is_replaced() {
    for fail in [Fail::MemoryAtLoad, Fail::MemoryAtPause] {
        let (fx, base) = with_base(CloneFrom::Chunks);
        fx.hv.fail.set(fail);
        let began = Instant::now();
        let (b, _) = build(&fx);
        assert!(began.elapsed() < Duration::from_secs(10));
        let l = how(&b);
        assert_eq!(
            (l.used, l.reason.as_deref()),
            (false, Some("base_failed")),
            "{l:?}"
        );
        let says = "the snapshot without A can't be used: guest crashed: the UFFD handler failed: chunk 7";
        assert_eq!(l.detail.as_deref(), Some(says));
        fx.assert_clean();

        fx.hv.fail.set(Fail::None);
        let want = wanted(&b).unwrap();
        assert_eq!(want.without, ["A"]);
        let other = try_base(&fx, &want).unwrap().unwrap();
        assert_ne!(other.id, base.id);
        put(&fx, "a", 4);
        assert_eq!(how(&build(&fx).0).base, Some(other.id));
    }
}

/// B's `plugin.yml` doesn't name A, but B turns itself off where A isn't.
#[test]
fn a_plugin_that_does_not_run_in_the_base_is_loaded_with_the_one_it_needs() {
    let fx = three(CloneFrom::Chunks);
    fx.hv.needs.set(Some(("B", "A")));
    build(&fx);
    put(&fx, "a", 2);
    let want = wanted(&build(&fx).0).unwrap();
    assert_eq!(want.without, ["A"]);
    let there = snapshots_in(&fx);
    let e = try_base(&fx, &want).unwrap_err();
    assert!(e.to_string().contains("B was off in a server without A"), "{e}");
    assert_eq!(snapshots_in(&fx), there);
    fx.assert_clean();

    put(&fx, "a", 3);
    let (b, _) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("no_base"));
    let want = wanted(&b).unwrap();
    assert_eq!(want.without, ["A", "B"]);
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 4);
    assert_eq!(how(&build(&fx).0).late, ["A", "B"]);
}

/// Whoever ends it doesn't wait for what its server is doing.
#[test]
fn a_base_that_has_to_end_does_so_in_the_middle_of_its_prep() {
    let fx = three(CloneFrom::Chunks);
    let prep = THREE.replace("prep = false", "prep = true");
    fx.hv.collects.set(true);
    try_build(&fx, &prep, &BuildOptions::default()).0.unwrap();
    put(&fx, "a", 2);
    let (b, _) = try_build(&fx, &prep, &BuildOptions::default());
    let want = wanted(&b.unwrap()).unwrap();
    let there = snapshots_in(&fx);

    *fx.hv.slow_gc.lock().unwrap() = true;
    std::thread::scope(|s| {
        let work = Behind::here();
        *fx.hv.behind.borrow_mut() = Some(work.clone());
        let ends = s.spawn({
            let (work, not_yet) = (work.clone(), fx.hv.slow_gc.clone());
            move || {
                // Its server is in the middle of the collection once it has taken the command.
                let t = Instant::now();
                while *not_yet.lock().unwrap() && t.elapsed() < Duration::from_secs(60) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                work.end();
                Instant::now()
            }
        });
        let r = crate::boot::with_cancel(work.cancel.clone(), || try_base(&fx, &want));
        let over = Instant::now();
        r.unwrap_err();
        assert!(over - ends.join().unwrap() < Duration::from_secs(5));
    });
    *fx.hv.behind.borrow_mut() = None;
    assert_eq!(snapshots_in(&fx), there);
    fx.assert_clean();

    // It says nothing of the server: the next build wants the same.
    assert!(!*fx.hv.slow_gc.lock().unwrap());
    assert!(try_base(&fx, &want).unwrap().is_some());
}

/// On a host without huge pages to spare it may take minutes, in which the server's own watchdog stops it. That
/// is nothing that anyone's plugin or base could help.
#[test]
fn a_restored_server_that_needs_long_for_its_prep_is_no_snapshot() {
    let fx = three(CloneFrom::Chunks);
    let prep = THREE.replace("prep = false", "prep = true");
    let build = || try_build(&fx, &prep, &BuildOptions::default()).0.unwrap();
    fx.hv.collects.set(true);
    build();
    put(&fx, "a", 2);
    let base = try_base(&fx, &wanted(&build()).unwrap()).unwrap().unwrap();

    // The first one only.
    *fx.hv.slow_gc.lock().unwrap() = true;
    put(&fx, "a", 3);
    let began = Instant::now();
    let how_it_went = how(&build());
    assert!(!*fx.hv.slow_gc.lock().unwrap());
    assert!(began.elapsed() < Duration::from_secs(15));
    assert_eq!(how_it_went.reason.as_deref(), Some("snapshot_failed"));
    let detail = how_it_went.detail.unwrap();
    assert!(detail.contains("garbage collection"), "{detail}");

    put(&fx, "a", 4);
    assert_eq!(how(&build()).base, Some(base.id));
}

#[test]
fn a_base_that_has_to_end_is_never_committed() {
    for (clones, at) in [
        (CloneFrom::Hot, "pause + snapshot/create"),
        (CloneFrom::Hot, " MiB → "),
        (CloneFrom::Hot, "snp_"),
        (CloneFrom::Chunks, "pause + snapshot/create"),
        (CloneFrom::Chunks, "snp_"),
    ] {
        let fx = three(clones);
        build(&fx);
        put(&fx, "a", 2);
        let want = wanted(&build(&fx).0).unwrap();
        let there = snapshots_in(&fx);
        let hot = || std::fs::read_dir(fx.store.hot_dir(&fx.hot_kind)).map_or(0, |d| d.count());
        let hot_before = hot();
        let cancel = Arc::new(AtomicBool::new(false));
        let r = crate::boot::with_cancel(cancel.clone(), || {
            try_base_and(&fx, &want, &mut |m| {
                if m.contains(at) {
                    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            })
        });
        assert!(cancel.load(std::sync::atomic::Ordering::SeqCst), "{at}");
        r.unwrap_err();
        assert_eq!((snapshots_in(&fx), hot()), (there, hot_before), "{at}");
        fx.assert_clean();
        assert!(try_base(&fx, &want).unwrap().is_some(), "nor is it remembered");
    }
}

#[test]
fn a_base_that_cannot_be_made_is_not_wanted_again() {
    let fx = three(CloneFrom::Chunks);
    build(&fx);
    put(&fx, "a", 2);
    let want = wanted(&build(&fx).0).unwrap();
    // One that gave way says nothing of the server, nor does one that got no CPU.
    let gone = Arc::new(AtomicBool::new(true));
    crate::boot::with_cancel(gone, || try_base(&fx, &want)).unwrap_err();
    fx.hv.fail.set(Fail::Boot);
    let e = try_base(&fx, &want).unwrap_err();
    assert!(crate::boot::took_too_long(&e), "{e}");
    // Nor one whose snapshot the host couldn't write.
    fx.hv.fail.set(Fail::Snapshot);
    try_base(&fx, &want).unwrap_err();
    fx.hv.fail.set(Fail::None);
    put(&fx, "a", 3);
    let want = wanted(&build(&fx).0).unwrap();
    fx.hv.fail.set(Fail::Pause);
    try_base(&fx, &want).unwrap_err();
    fx.hv.fail.set(Fail::None);
    put(&fx, "a", 4);
    let (b, events) = build(&fx);
    let l = how(&b);
    assert_eq!(l.reason.as_deref(), Some("base_not_made"));
    let why = "whole build: there is no snapshot without A: boot failed: pause: 400 boom";
    assert!(events.iter().any(|m| m.starts_with(why)), "{events:?}");
    assert!(wanted(&b).is_none());
    fx.assert_clean();
}

#[test]
fn where_nothing_is_restored_every_build_is_whole() {
    let fx = three(CloneFrom::Chunks);
    fx.clones.set(None);
    build(&fx);
    put(&fx, "a", 2);
    let (b, events) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("backend"));
    assert!(wanted(&b).is_none() && !events.iter().any(|m| m.contains("whole build")));
    // A server without plugins has nothing to say.
    let bare = THREE.replace("plugins = [\"./plugins\"]\n", "");
    let (r, _) = try_build(&fx, &bare, &BuildOptions::default());
    assert!(layering(&r.unwrap().manifest).is_none());
}

#[test]
fn a_layered_snapshot_has_an_image_of_its_own_when_it_is_asked_for() {
    let (fx, base) = with_base(CloneFrom::Chunks);
    let (b, _) = build(&fx);
    let opened = PathBuf::from(&b.manifest.artifacts.images[1].path);
    assert_eq!(opened, PathBuf::from(&base.artifacts.images[1].path));
    let h = http(online());
    let own = |m: &Manifest| fx.builder(&h, None).own_image(m, &mut |_, _| ()).unwrap();
    let (path, meta) = own(&b.manifest);
    assert_ne!(path, opened);
    assert_eq!(
        plugins_in(&path),
        ["plugins/a.jar", "plugins/b.jar", "plugins/c.jar"]
    );
    assert_eq!(meta.sha256, sha256_file(&path).unwrap());
    assert_eq!(own(&b.manifest).0, path);

    // One from another host, whose recipe isn't here.
    std::fs::remove_dir_all(fx.store.recipe_dir(&b.manifest.fingerprint.recipe_hash)).unwrap();
    let e = fx
        .builder(&h, None)
        .own_image(&b.manifest, &mut |_, _| ())
        .unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    let e = e.to_string();
    assert!(
        e.contains("build the recipe here") && e.contains("--no-layers"),
        "{e}"
    );
}

/// It goes to other stores with what is made of it: under the name that a build there gives its own image of
/// that recipe, it would be taken for that one.
#[test]
fn a_bases_image_is_called_by_what_is_in_it() {
    let (fx, base) = with_base(CloneFrom::Chunks);
    let image = base.artifacts.server_image().unwrap();
    let path = fx.store.base_image(&image.sha256);
    assert_eq!(Path::new(&image.path), path);
    assert_eq!(crate::remote::image_of(&base), Some(image));
    let (layered, _) = build(&fx);
    assert!(how(&layered).used);
    assert_eq!(layered.manifest.artifacts.server_image(), Some(image));
    assert!(crate::remote::image_of(&layered.manifest).is_some());

    // The recipe's own has another name, though it is the same directory.
    std::fs::remove_file(fx.dir.join("plugins/a.jar")).unwrap();
    let whole = THREE.replace("prep = false", "prep = false\nlayers = false");
    let (r, _) = try_build(&fx, &whole, &BuildOptions::default());
    let own = r.unwrap().manifest;
    let theirs = own.artifacts.server_image().unwrap();
    assert_eq!(plugins_in(Path::new(&theirs.path)), plugins_in(&path));
    assert_ne!(theirs.path, image.path);
    assert!(crate::remote::image_of(&own).is_none());

    // It is found again: a base that gave way isn't baked twice.
    std::fs::remove_dir_all(fx.store.snapshot_dir(&base.id)).unwrap();
    put(&fx, "a", 4);
    let (b, _) = build(&fx);
    let bakes = fx.calls().bakes.len();
    let again = try_base(&fx, &wanted(&b).unwrap()).unwrap().unwrap();
    assert_eq!(again.artifacts.server_image(), Some(image));
    assert_eq!(fx.calls().bakes.len(), bakes);
}

/// Somebody who makes bases: what a build asks of them.
#[derive(Default)]
struct Maker {
    making: Mutex<Option<WantedBase>>,
    fitted: Mutex<Vec<bool>>,
    full: Mutex<Option<&'static str>>,
}

impl Bases for Arc<Maker> {
    fn make_way(&self, fits: &dyn Fn(&WantedBase) -> bool, waits: &mut dyn FnMut()) -> bool {
        let fitted = self.making.lock().unwrap().as_ref().is_some_and(fits);
        self.fitted.lock().unwrap().push(fitted);
        if fitted {
            waits();
        }
        fitted
    }

    fn no_room(&self, mem: u64) -> Option<&'static str> {
        assert_eq!(mem >> 20, 2048);
        *self.full.lock().unwrap()
    }
}

#[test]
fn a_build_waits_only_for_the_base_that_it_lacks() {
    let mut fx = three(CloneFrom::Chunks);
    let maker = Arc::new(Maker::default());
    fx.bases = Some(Box::new(maker.clone()));
    build(&fx);
    put(&fx, "a", 2);
    let want = wanted(&build(&fx).0).unwrap();
    *maker.making.lock().unwrap() = Some(want.clone());
    put(&fx, "a", 3);
    let (_, events) = build(&fx);
    assert!(events.iter().any(|m| m.contains("waiting for it")), "{events:?}");
    // Another plugin changed, which that base has as it was.
    put(&fx, "b", 2);
    build(&fx);
    // It is there by now.
    put(&fx, "b", 1);
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 4);
    assert!(how(&build(&fx).0).used);
    // Nor for a server that takes none, or a cached one at all.
    build(&fx);
    let whole = THREE.replace("prep = false", "prep = false\nlayers = false");
    try_build(&fx, &whole, &BuildOptions::default()).0.unwrap();
    assert_eq!(
        *maker.fitted.lock().unwrap(),
        [false, false, true, false, false, false]
    );
}

/// The base that is there takes a plugin that failed; the one in the making has it.
#[test]
fn a_build_waits_for_a_base_with_the_plugin_that_did_not_load() {
    let (mut fx, _) = with_base(CloneFrom::Chunks);
    put(&fx, "b", 2);
    let both = wanted(&build(&fx).0).unwrap();
    assert_eq!(both.without, ["A", "B"]);
    try_base(&fx, &both).unwrap().unwrap();
    let maker = Arc::new(Maker::default());
    fx.bases = Some(Box::new(maker.clone()));
    fx.hv.load_says.set(Some("failed\tB did not enable: no\n"));
    put(&fx, "b", 3);
    let (b, _) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("load_failed"));
    fx.hv.load_says.set(None);
    let want = wanted(&b).unwrap();
    assert_eq!(want.without, ["A"]);
    *maker.making.lock().unwrap() = Some(want.clone());
    put(&fx, "a", 7);
    let (b, events) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("failed_before"));
    assert!(events.iter().any(|m| m.contains("waiting for it")), "{events:?}");
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 8);
    assert_eq!(how(&build(&fx).0).late, ["A"]);
    assert_eq!(*maker.fitted.lock().unwrap(), [false, true, false]);
}

/// Whoever hears which base comes next waits for it, so none is told of on a full host, whatever else a build says.
#[test]
fn no_build_speaks_of_a_next_base_that_there_is_no_room_for() {
    let (mut fx, _) = with_base(CloneFrom::Chunks);
    let maker = Arc::new(Maker::default());
    fx.bases = Some(Box::new(maker.clone()));
    // Why a build with version `v` of these is whole, if it is, and which base it wants.
    let next = |full: Option<&'static str>, plugins: &[&str], v, says| {
        *maker.full.lock().unwrap() = full;
        plugins.iter().for_each(|p| put(&fx, p, v));
        fx.hv.load_says.set(says);
        let (b, _) = build_again(&fx, &BuildOptions::default());
        let l = layering(&b.manifest).unwrap();
        let want = wanted(&b).expect("room may come");
        let told = if full.is_some() {
            vec![]
        } else {
            want.without.clone()
        };
        assert_eq!(l.next_late, told, "{l:?}");
        (l.reason.unwrap_or_default(), want)
    };
    let full = Some("the disk is nearly full");
    let all = ["a", "b", "c", "d"];
    assert_eq!(next(full, &all, 4, None).0, "no_room");
    let (reason, want) = next(None, &all, 4, None);
    assert_eq!(reason, "no_base");
    try_base(&fx, &want).unwrap().unwrap();
    // The base that is there does, but three that haven't changed for long are loaded into it.
    for v in 5..9 {
        put(&fx, "a", v);
        assert!(how(&build(&fx).0).used);
    }
    for room in [full, None] {
        let (reason, want) = next(room, &["a"], 9, None);
        assert_eq!((reason.as_str(), &want.without[..]), ("", &["A".to_owned()][..]));
    }
    // It doesn't for a plugin that fails.
    let fails = Some("failed\tB did not enable: no\tB\n");
    for (room, v) in [(full, 10), (None, 11)] {
        let (reason, want) = next(room, &["a", "b"], v, fails);
        assert_eq!(
            (reason.as_str(), &want.without[..]),
            ("load_failed", &["A".to_owned()][..])
        );
    }
}

#[test]
fn a_build_says_when_there_is_no_room_for_the_base_that_it_lacks() {
    let mut fx = three(CloneFrom::Chunks);
    let maker = Arc::new(Maker::default());
    fx.bases = Some(Box::new(maker.clone()));
    *maker.full.lock().unwrap() = Some("the disk is nearly full");
    assert_eq!(how(&build(&fx).0).reason.as_deref(), Some("first_build"));
    put(&fx, "a", 2);
    let (b, events) = build(&fx);
    let (l, says) = (
        how(&b),
        "there is no snapshot without A yet, and no room for one: the disk is nearly full",
    );
    assert_eq!(
        (l.reason.as_deref(), l.detail.as_deref()),
        (Some("no_room"), Some(says))
    );
    assert!(events.contains(&format!("whole build: {says}")), "{events:?}");
    // Room may come, but nobody knows when.
    assert!(l.next_late.is_empty());
    let want = wanted(&b).unwrap();
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 3);
    assert!(how(&build(&fx).0).used, "one that is there is of use");
}
