//! Layered builds ([`crate::build::layered`]) against the guest's own code with a scripted load agent.

use super::*;
use crate::build::layered::{Bases, CloneFrom, WantedBase};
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

fn try_base(fx: &Fx, want: &WantedBase) -> Result<Option<Manifest>> {
    let h = http(online());
    let mut seen = |_, _| ();
    fx.builder(&h, None).make_base(want, &mut seen)
}

/// [`three`] once it was built, A changed, and there is a base without it.
fn with_base(clones: CloneFrom) -> (Fx, Manifest) {
    let fx = three(clones);
    build(&fx);
    put(&fx, "a", 2);
    let (b, _) = build(&fx);
    let base = try_base(&fx, &b.wants_base.unwrap()).unwrap().unwrap();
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
        assert!(first.wants_base.is_none() && !events.iter().any(|m| m.contains("whole build")));

        put(&fx, "a", 2);
        let (second, events) = build(&fx);
        assert_eq!(how(&second).reason.as_deref(), Some("no_base"));
        assert!(
            events.contains(&"whole build: there is no base without A yet".into()),
            "{events:?}"
        );
        let want = second.wants_base.unwrap();
        assert_eq!(want.without, ["A"]);
        let base = try_base(&fx, &want).unwrap().unwrap();
        assert!(is_base(&base) && !is_layered(&base) && base.name.is_none());
        let own = PathBuf::from(&base.artifacts.images[1].path);
        assert_eq!(plugins_in(&own), ["plugins/b.jar", "plugins/c.jar"]);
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
        assert!(l.reason.is_none() && third.wants_base.is_none());
        assert!(
            events.contains(&"loading A into it".into())
                && events.contains(&"late plugins: [A] no database".into())
        );
        for stat in ["restore_ms", "load_plugins_ms", "warmup_ms", "snapshot_create_ms"] {
            assert!(
                third.manifest.stats.contains_key(stat),
                "{stat}: {:?}",
                third.manifest.stats
            );
        }
        // The visitor came to the base, and the recipe's lines to the clone.
        assert!(!third.manifest.stats.contains_key("warmup_join_ms"));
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
        assert!(!r.cached && r.wants_base.is_none());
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
        assert_eq!(b.wants_base.unwrap().without, ["B"]);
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

#[test]
fn what_does_not_load_is_built_whole_and_not_tried_again() {
    let refused = "refused\tA needs D, which isn't there\n";
    let failed = "failed\tA did not enable: no\n";
    type Said = Option<&'static str>;
    let cases: [(Fail, Said, Said, &str, &str); 5] = [
        (Fail::None, Some(refused), None, "refused", "A needs D"),
        (Fail::None, Some(failed), None, "load_failed", "A did not enable"),
        (
            Fail::None,
            None,
            Some("boom at noon"),
            "load_failed",
            "the server logged: ",
        ),
        (Fail::PauseClone, None, None, "load_failed", "pause: 400"),
        (Fail::Restore, None, None, "base_failed", "couldn't be restored: "),
    ];
    for (fail, says, logs, reason, detail) in cases {
        let (fx, _) = with_base(CloneFrom::Chunks);
        fx.hv.fail.set(fail);
        fx.hv.load_says.set(says);
        fx.hv.load_logs.set(logs);
        let opts = BuildOptions {
            fail_on_log: vec!["boom".into()],
            force: true,
            ..Default::default()
        };
        let before = counts(&fx);
        let (r, events) = try_build(&fx, THREE, &opts);
        let l = how(&r.unwrap());
        assert_eq!((l.used, l.reason.as_deref()), (false, Some(reason)));
        assert!(l.detail.as_deref().unwrap().contains(detail), "{l:?}");
        assert!(
            events.contains(&format!("whole build: {}", l.detail.unwrap())),
            "{events:?}"
        );
        assert_eq!((counts(&fx).0, counts(&fx).1), (before.0 + 1, before.1 + 1));

        // Not tried again with these plugins on this base.
        let (r, _) = try_build(&fx, THREE, &opts);
        let r = r.unwrap();
        let again = if fail == Fail::Restore {
            "no_base"
        } else {
            "failed_before"
        };
        assert_eq!(how(&r).reason.as_deref(), Some(again));
        assert_eq!(counts(&fx).1, before.1 + 1);
        fx.assert_clean();
        // Others are.
        if fail != Fail::Restore {
            put(&fx, "a", 4);
            fx.hv.fail.set(Fail::None);
            fx.hv.load_says.set(None);
            fx.hv.load_logs.set(None);
            assert!(how(&build(&fx).0).used);
        }
    }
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

/// The daemon writes the disk tier afterwards, and a base that is read from it is of no use before.
#[test]
fn a_base_is_there_once_a_build_can_read_it() {
    let fx = three(CloneFrom::Chunks);
    build(&fx);
    put(&fx, "a", 2);
    let want = build(&fx).0.wants_base.unwrap();
    fx.defer.set(true);
    let base = try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 3);
    let (b, _) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("no_base"));
    assert!(try_base(&fx, &want).unwrap().is_none(), "but it isn't made twice");
    let go = AtomicBool::new(false);
    snapshots::finish_disk_tier(&fx.store, &base.id, &go, &snapshots::compress_now).unwrap();
    put(&fx, "a", 4);
    assert_eq!(how(&build(&fx).0).base, Some(base.id));
}

#[test]
fn a_base_that_cannot_be_made_is_not_wanted_again() {
    let fx = three(CloneFrom::Chunks);
    build(&fx);
    put(&fx, "a", 2);
    let want = build(&fx).0.wants_base.unwrap();
    // One that gave way says nothing of the server.
    let gone = Arc::new(AtomicBool::new(true));
    crate::boot::with_cancel(gone, || try_base(&fx, &want)).unwrap_err();
    put(&fx, "a", 3);
    let want = build(&fx).0.wants_base.unwrap();
    fx.hv.fail.set(Fail::Boot);
    try_base(&fx, &want).unwrap_err();
    fx.hv.fail.set(Fail::None);
    put(&fx, "a", 4);
    let (b, _) = build(&fx);
    assert!(b.wants_base.is_none());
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
    assert!(b.wants_base.is_none() && !events.iter().any(|m| m.contains("whole build")));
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
    assert_eq!(own(&base).0, opened);
}

#[test]
fn no_other_store_has_an_image_of_the_name_of_a_bases() {
    let name = |m: &Manifest| {
        PathBuf::from(&m.artifacts.images[1].path)
            .file_name()
            .unwrap()
            .to_owned()
    };
    let ((here, base), (_there, theirs)) = (with_base(CloneFrom::Chunks), with_base(CloneFrom::Chunks));
    assert_eq!(base.fingerprint.recipe_hash, theirs.fingerprint.recipe_hash);
    assert_ne!(
        name(&base),
        name(&theirs),
        "a snapshot may bring its image to a store with that base"
    );
    // This one finds it again: a base that gave way isn't baked twice.
    std::fs::remove_dir_all(here.store.snapshot_dir(&base.id)).unwrap();
    let (b, _) = build(&here);
    let bakes = here.calls().bakes.len();
    let again = try_base(&here, &b.wants_base.unwrap()).unwrap().unwrap();
    assert_eq!((name(&again), here.calls().bakes.len()), (name(&base), bakes));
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
    let want = build(&fx).0.wants_base.unwrap();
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
    let both = build(&fx).0.wants_base.unwrap();
    assert_eq!(both.without, ["A", "B"]);
    try_base(&fx, &both).unwrap().unwrap();
    let maker = Arc::new(Maker::default());
    fx.bases = Some(Box::new(maker.clone()));
    fx.hv.load_says.set(Some("failed\tB did not enable: no\n"));
    put(&fx, "b", 3);
    let (b, _) = build(&fx);
    assert_eq!(how(&b).reason.as_deref(), Some("load_failed"));
    fx.hv.load_says.set(None);
    let want = b.wants_base.unwrap();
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
    let want = b.wants_base.unwrap();
    try_base(&fx, &want).unwrap().unwrap();
    put(&fx, "a", 3);
    assert!(how(&build(&fx).0).used, "one that is there is of use");
}
