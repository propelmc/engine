//! Layered builds ([`crate::build::layered`]) against the guest's own code with a scripted load agent.

use super::*;
use crate::behind::Behind;
use crate::build::layered::{Bases, CloneFrom, WantedBase};
use crate::first::First;
use crate::layers::{is_base, is_layered, layering};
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
    let yml = format!("name: {}\nmain: x.Y\nversion: {v}\n", name.to_uppercase());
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

fn how(b: &Built) -> Layering {
    layering(&b.manifest).unwrap()
}

fn counts(fx: &Fx) -> (usize, usize, usize) {
    let c = fx.calls();
    (c.boots.len(), c.clones.len(), c.loads.len())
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

        put(&fx, "a", 2);
        let (second, events) = build(&fx);
        assert_eq!(how(&second).reason.as_deref(), Some("no_base"));
        assert!(
            events.contains(&"whole build: there is no base without A yet".into()),
            "{events:?}"
        );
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
        // Its warmup line may be A's.
        let log = std::fs::read_to_string(fx.store.snapshot_dir(&base.id).join("boot.log")).unwrap();
        assert!(!log.contains("successfully created") && base.stats.contains_key("warmup_join_ms"));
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
    let bare = THREE
        .lines()
        .filter(|l| !l.starts_with("warmup"))
        .collect::<Vec<_>>()
        .join("\n");
    let (r, _) = try_build(&fx, &bare, &BuildOptions::default());
    let r = r.unwrap();
    assert!(!r.cached && r.manifest.id != base.id);
    assert_eq!(r.manifest.fingerprint, base.fingerprint);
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
            detail: "A found no network, which a bake would have given: ",
            other: "failed_before",
            ..failed()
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
            detail: "no snapshot could be made of base ",
            again: "snapshot_failed",
            ..Case::default()
        },
        // What else the server says is for whoever loads plugins into one that runs: it is asked itself.
        Case {
            says: Some("unlike\t\tB doesn't run\n"),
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
            fail_on_log: vec!["boom".into()],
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
        assert!(events.contains(&format!("whole build: {detail}")), "{events:?}");
        assert_eq!((counts(&fx).0, counts(&fx).1), (before.0 + 1, before.1 + 1));

        let (r, _) = build_again(&fx, &opts);
        assert_eq!(how(&r).reason.as_deref(), Some(c.again));
        let is_tried = c.again == c.reason;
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

/// A plugin that is off after every start loses nothing in a base, or by coming late.
#[test]
fn a_plugin_that_a_start_has_off_too_stands_in_nobodys_way() {
    let fx = three(CloneFrom::Chunks);
    fx.hv.off.set(Some("B"));
    build(&fx);
    put(&fx, "a", 2);
    let want = wanted(&build(&fx).0).unwrap();
    assert_eq!(want.without, ["A"]);
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 3);
    let (b, events) = build(&fx);
    let l = how(&b);
    assert_eq!((l.used, l.problems.len()), (true, 2), "{l:?}");
    let says = "late plugins: B is off, as after a start";
    assert!(events.contains(&says.into()), "{events:?}");

    // Of A itself nobody knows before a whole build has tried that version.
    fx.hv.off.set(Some("A"));
    put(&fx, "a", 4);
    assert_eq!(how(&build(&fx).0).reason.as_deref(), Some("load_failed"));
    let clones = counts(&fx).1;
    let l = how(&build_again(&fx, &BuildOptions::default()).0);
    assert_eq!(l.reason.as_deref(), Some("failed_before"));
    let why = "A was off in the last build's server, and so isn't loaded into a running one";
    assert_eq!((l.detail.as_deref(), counts(&fx).1), (Some(why), clones));
    // That isn't held against the next.
    fx.hv.off.set(None);
    put(&fx, "a", 5);
    assert!(how(&build(&fx).0).used);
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
    assert!(
        l.detail
            .unwrap()
            .ends_with("it went, to make room for this build")
    );
    assert_eq!(wanted(&b).unwrap().without, ["A"]);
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
    assert!(l.detail.unwrap().contains("its server logged: "));
    // It is seen before anything is loaded, and no other base of that recipe would do.
    assert_eq!(counts(&fx), (before.0 + 1, before.1 + 1, before.2));
    let l = how(&build_again(&fx, &opts).0);
    assert_eq!(l.reason.as_deref(), Some("base_not_made"));
    assert_eq!(counts(&fx), (before.0 + 2, before.1 + 1, before.2));
    let opts = BuildOptions {
        force: true,
        ..Default::default()
    };
    assert!(how(&try_build(&fx, THREE, &opts).0.unwrap()).used);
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

    // What a clone of it asks for first is no part of what is made of the clone: its memory is another.
    let dir = fx.store.snapshot_dir(&other.id);
    let known = First::unknown(2 << 20).next(vec![7]);
    known.write(&dir).unwrap();
    put(&fx, "a", 4);
    let (b, _) = build(&fx);
    assert_eq!(how(&b).base, Some(other.id));
    let made = fx.store.snapshot_dir(&b.manifest.id);
    assert!(made.join(crate::store::MANIFEST).exists() && !made.join(crate::first::FILE).exists());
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
        let says = format!(
            "base {} can't be used: guest crashed: the UFFD handler failed: chunk 7",
            base.id
        );
        assert_eq!(l.detail, Some(says));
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
    let quick = "case $* in *GC.run*) echo Command executed successfully;; esac";
    fx.hv.jcmd.set(Some(quick));
    try_build(&fx, &prep, &BuildOptions::default()).0.unwrap();
    put(&fx, "a", 2);
    let (b, _) = try_build(&fx, &prep, &BuildOptions::default());
    let want = wanted(&b.unwrap()).unwrap();
    let there = snapshots_in(&fx);

    fx.hv.jcmd.set(Some("sleep 20"));
    std::thread::scope(|s| {
        let (tell, preps) = std::sync::mpsc::channel();
        let work = Behind::here();
        *fx.hv.behind.borrow_mut() = Some(work.clone());
        let ends = s.spawn({
            let work = work.clone();
            move || {
                preps.recv().unwrap();
                std::thread::sleep(Duration::from_millis(200));
                work.end();
                Instant::now()
            }
        });
        let r = crate::boot::with_cancel(work.cancel.clone(), || {
            try_base_and(&fx, &want, &mut |m| {
                if m.starts_with("GC.run") {
                    tell.send(()).unwrap();
                }
            })
        });
        let over = Instant::now();
        r.unwrap_err();
        assert!(over - ends.join().unwrap() < Duration::from_secs(5));
    });
    *fx.hv.behind.borrow_mut() = None;
    assert_eq!(snapshots_in(&fx), there);
    fx.assert_clean();

    // It says nothing of the server: the next build wants the same.
    fx.hv.jcmd.set(Some(quick));
    assert!(try_base(&fx, &want).unwrap().is_some());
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
    let why = "whole build: there is no base without A: boot failed: pause: 400 boom";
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
    let path = fx.store.image(&Store::content_key(&image.sha256));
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
        "there is no base without A yet, and no room for one: the disk is nearly full",
    );
    assert_eq!(
        (l.reason.as_deref(), l.detail.as_deref()),
        (Some("no_room"), Some(says))
    );
    assert!(events.contains(&format!("whole build: {says}")), "{events:?}");
    // Room may come.
    let want = wanted(&b).unwrap();
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 3);
    assert!(how(&build(&fx).0).used, "one that is there is of use");
}
