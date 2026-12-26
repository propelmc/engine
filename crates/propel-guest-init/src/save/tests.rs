use super::*;

const MINUTE: Duration = Duration::from_secs(60);
const SAVED: &str = "[08:11:18 INFO]: System chat: Saved the game";
const LISTED: &str = "[08:12:52 INFO]: System chat: There are 0 of a max of 20 players online: ";

fn at(s: u64) -> Duration {
    Duration::from_secs(s)
}

/// A server's worlds after `saves` saves, which each write `level.dat`, with `chunks` in a region file.
fn worlds(saves: i64, chunks: u64) -> Worlds {
    let file = |f: &str, at, len| (PathBuf::from(f), (at, 0, len, 1));
    Worlds(BTreeMap::from([
        file("world/level.dat", saves, 9),
        file("world/region/r.0.0.mca", 0, chunks),
    ]))
}

/// Looks at `w` every second from `from` to `to`; what the save does first, and when.
fn watch(s: &mut Save, w: &Worlds, from: u64, to: u64) -> Option<(u64, Step)> {
    (from..=to).find_map(|t| {
        let now = s.needs_worlds(at(t)).then(|| w.clone());
        s.look(now, at(t)).map(|step| (t, step))
    })
}

/// One that has just begun, and the last thing it said. Without the plugin the server's `list` is understood.
fn begin(has_plugin: bool, timeout: Duration) -> (Save, String) {
    let (mut s, mut lines) = Save::begin(has_plugin, timeout);
    if !has_plugin {
        assert_eq!(lines[0], "list");
        assert_eq!(s.logged(LISTED, at(0)), None);
    }
    (s, lines.pop().unwrap())
}

fn say(line: &str) -> Step {
    Step::Say(line.to_owned())
}

fn failed(step: Option<Step>) -> String {
    match step {
        Some(Step::Failed(why)) => why,
        other => panic!("not failed: {other:?}"),
    }
}

/// One with the plugin, whose server doesn't know its command.
fn without_its_plugin() -> Save {
    let (mut s, line) = begin(true, MINUTE);
    assert_eq!(
        s.logged("[I]: Unknown or incomplete command. See below for error", at(0)),
        None
    );
    assert_eq!(
        s.logged(&format!("{line}<--[HERE]"), at(0)),
        Some(say(flush::SAVE_ALL))
    );
    s
}

#[test]
fn the_plugins_word_is_enough_and_its_no_is_final() {
    let (mut s, line) = begin(true, MINUTE);
    let nonce = line.strip_prefix("propel:flush ").unwrap();
    assert!(
        !s.needs_worlds(at(19)),
        "no file is looked at for a plugin that answers"
    );
    assert_eq!(watch(&mut s, &worlds(1, 1), 0, 19), None);
    let done = s.logged(&format!("[I]: [PropelFlush] done {nonce} ms=4"), at(19));
    assert_eq!(done, Some(Step::Saved(saved(at(19), "plugin", None))));

    let (mut s, line) = begin(true, MINUTE);
    let nonce = line.strip_prefix("propel:flush ").unwrap();
    let no = s.logged(&format!("[W]: [PropelFlush] failed {nonce}: disk full"), at(1));
    assert_eq!(failed(no), "the flush plugin failed: disk full");
}

#[test]
fn without_the_plugin_paper_saves_itself_and_its_files_have_to_be_at_rest() {
    let mut s = without_its_plugin();
    assert_eq!(s.logged(SAVED, at(1)), Some(say("minecraft:list")));
    assert_eq!(s.logged(LISTED, at(1)), None);
    // It goes on writing chunks after its word.
    for t in 1..8 {
        assert_eq!(watch(&mut s, &worlds(2, t), t, t), None);
    }
    let (t, step) = watch(&mut s, &worlds(2, 7), 8, 60).unwrap();
    assert_eq!(t, 12, "5 s after the last change");
    let Step::Saved(it) = step else { panic!("{step:?}") };
    assert_eq!((it.at, it.mechanism), (at(1), "save-all"));
    let why = it.instead.unwrap();
    assert!(
        why.contains("doesn't know `propel:flush`") && why.contains("`Saved the game`"),
        "{why}"
    );
    let as_of = "The volume has the world as it was when it said so, 11 s ago";
    assert!(why.ends_with(as_of), "{why}");

    // One that stands still changes no file either.
    let mut s = without_its_plugin();
    s.logged(SAVED, at(1));
    let (t, step) = watch(&mut s, &worlds(2, 1), 1, 60).unwrap();
    let why = failed(Some(step));
    assert!(t == 60 && why.ends_with("answered nothing after that"), "{why}");
}

#[test]
fn files_that_never_rest_an_error_and_no_world_at_all_are_no_save() {
    let mut s = without_its_plugin();
    s.logged(SAVED, at(1));
    s.logged(LISTED, at(1));
    let step = (1..=60).find_map(|t| s.look(Some(worlds(2, t)), at(t)));
    let why = failed(step);
    assert!(why.contains("went on changing"), "{why}");

    // Also one that comes after its word. Its save is over by then, and nothing can make up for the error.
    let error = "[08:11:03 ERROR]: Failed to save chunk [3, 4]";
    let is_it = |step: Step| {
        let why = failed(Some(step));
        assert!(
            why.ends_with("the server logged: [08:11:03 ERROR]: Failed to save chunk [3, 4]"),
            "{why}"
        );
    };
    for before in [true, false] {
        let mut s = without_its_plugin();
        if before {
            // The first line that says something.
            s.logged("[08:11:03 ERROR]: --- DO NOT REPORT THIS TO PAPER ---", at(1));
            s.logged(error, at(1));
            s.logged("[08:11:03 ERROR]: Another one", at(1));
        }
        s.logged(SAVED, at(1));
        assert_eq!(watch(&mut s, &worlds(2, 1), 1, 2), None, "it has to be over");
        if !before {
            s.logged(error, at(2));
        }
        s.logged(LISTED, at(2));
        let (t, step) = watch(&mut s, &worlds(2, 1), 2, 60).unwrap();
        assert_eq!(t, 2);
        is_it(step);
    }
    // Without its word: once its files are at rest.
    let mut s = without_its_plugin();
    s.logged(error, at(1));
    let (t, step) = watch(&mut s, &worlds(2, 1), 1, 60).unwrap();
    assert_eq!(t, 25);
    is_it(step);

    let mut s = without_its_plugin();
    s.logged(SAVED, at(1));
    s.logged(LISTED, at(1));
    let (_, step) = watch(&mut s, &Worlds::default(), 2, 60).unwrap();
    let why = failed(Some(step));
    assert!(why.contains("no level.dat was found"), "{why}");
}

#[test]
fn a_silent_plugin_is_given_up_after_a_third_of_the_time_and_may_still_answer() {
    let begin = || {
        let (mut s, line) = begin(true, MINUTE);
        let list = watch(&mut s, &worlds(1, 1), 0, 60);
        assert_eq!(list, Some((20, say("minecraft:list"))));
        assert_eq!(s.logged(LISTED, at(20)), None);
        let save = watch(&mut s, &worlds(1, 1), 20, 60);
        assert_eq!(save, Some((20, say(flush::SAVE_ALL))));
        (s, line.replace("propel:flush", "[I]: [PropelFlush] done"))
    };
    let (mut s, _) = begin();
    s.logged(SAVED, at(21));
    s.logged(LISTED, at(21));
    let (t, step) = watch(&mut s, &worlds(2, 1), 21, 60).unwrap();
    let Step::Saved(it) = step else { panic!("{step:?}") };
    assert_eq!(t, 26);
    assert!(
        it.instead
            .unwrap()
            .starts_with("the flush plugin said nothing for 20 s")
    );

    // Its files were at rest before its word too: that doesn't count.
    let (mut s, _) = begin();
    assert_eq!(watch(&mut s, &worlds(1, 1), 21, 29), None);
    s.logged(SAVED, at(30));
    s.logged(LISTED, at(30));
    assert_eq!(watch(&mut s, &worlds(1, 1), 30, 60).unwrap().0, 35);
    // With an error it is waited for to the end: the plugin may still have saved everything.
    let (mut s, done) = begin();
    s.logged("[08:11:03 ERROR]: x", at(21));
    s.logged(SAVED, at(21));
    s.logged(LISTED, at(21));
    assert_eq!(watch(&mut s, &worlds(1, 1), 21, 59), None);
    let it = Step::Saved(saved(at(59), "plugin", None));
    assert_eq!(s.logged(&done, at(59)), Some(it));

    // It was only slow. The server isn't stopped in the save that it was asked for since.
    let (mut s, done) = begin();
    assert_eq!(s.logged(&done, at(30)), None);
    assert_eq!(watch(&mut s, &worlds(2, 1), 30, 30), None);
    assert_eq!(s.logged(SAVED, at(31)), Some(say("minecraft:list")));
    let end = watch(&mut s, &worlds(2, 1), 31, 60);
    assert_eq!(end, Some((31, Step::Saved(saved(at(30), "plugin", None)))));
    // No longer than until its files are at rest.
    let (mut s, done) = begin();
    s.logged(&done, at(30));
    assert_eq!(watch(&mut s, &worlds(2, 1), 30, 60).unwrap().0, 35);

    // Its no counts then too.
    let (mut s, done) = begin();
    let why = failed(s.logged(&done.replace("done", "failed"), at(30)));
    assert!(why.contains("the flush plugin failed"), "{why}");
    // A refused `save-all flush` ends nothing while it may answer.
    let (mut s, done) = begin();
    assert_eq!(s.logged("save-all flush<--[HERE]", at(20)), None);
    s.logged(&done, at(30));
    assert!(matches!(
        watch(&mut s, &worlds(1, 1), 30, 60),
        Some((_, Step::Saved(_)))
    ));
}

#[test]
fn no_save_comes_behind_one_that_still_runs() {
    // The plugin is slow, or the server hangs: it doesn't answer `list` either.
    let begun = || {
        let (mut s, line) = begin(true, MINUTE);
        // Somebody else's `list`, before.
        s.logged(LISTED, at(19));
        let list = watch(&mut s, &worlds(1, 1), 0, 60);
        assert_eq!(list, Some((20, say("minecraft:list"))));
        assert!(!s.needs_worlds(at(21)));
        assert_eq!(watch(&mut s, &worlds(1, 1), 21, 59), None);
        (s, line.replace("propel:flush", "[I]: [PropelFlush] done"))
    };
    let (mut s, done) = begun();
    let it = Step::Saved(saved(at(59), "plugin", None));
    assert_eq!(s.logged(&done, at(59)), Some(it));
    let (mut s, _) = begun();
    let why = failed(s.look(None, at(60)));
    assert!(why.contains("the server hangs, or is still saving"), "{why}");

    // So with a slow vanilla save, whose server's `list` is known.
    let (mut s, _) = begin(false, MINUTE);
    let list = watch(&mut s, &worlds(1, 1), 0, 60);
    assert_eq!(list, Some((20, say("list"))));
    assert_eq!(watch(&mut s, &worlds(1, 1), 21, 45), None);
    assert_eq!(s.logged(SAVED, at(45)), Some(say("list")));
    assert_eq!(watch(&mut s, &worlds(2, 1), 45, 59), None);
    s.logged(LISTED, at(59));
    let it = Step::Saved(saved(at(45), "save-all", None));
    assert_eq!(s.look(None, at(59)), Some(it));
}

#[test]
fn vanillas_word_is_enough_and_its_no_ends_it() {
    let (mut s, line) = begin(false, MINUTE);
    assert_eq!(line, flush::SAVE_ALL);
    assert_eq!(s.logged("[I]: <Bob> Saved the game", at(1)), None);
    assert_eq!(s.logged(SAVED, at(1)), Some(say("list")));
    assert!(!s.needs_worlds(at(1)));
    assert_eq!(s.look(None, at(1)), None);
    s.logged(LISTED, at(2));
    let it = Step::Saved(saved(at(1), "save-all", None));
    assert_eq!(s.look(None, at(2)), Some(it.clone()));
    // Nobody understands its `list`: its files are at rest then.
    let (mut s, _) = Save::begin(false, MINUTE);
    s.logged(SAVED, at(1));
    let step = watch(&mut s, &worlds(1, 1), 1, 60).unwrap();
    assert_eq!(step, (6, it));

    let (mut s, _) = begin(false, MINUTE);
    let no = "[08:11:18 INFO]: System chat: Unable to save the game (is there enough disk space?)";
    let why = failed(s.logged(no, at(1)));
    assert!(why.contains("enough disk space?"), "{why}");
    let (mut s, _) = begin(false, MINUTE);
    failed(s.logged("save-all flush<--[HERE]", at(1)));
}

/// A server without the plugin that knows neither `list`'s words nor `Saved the game`: it was asked for a second
/// save once its files were at rest.
fn of_other_words() -> Save {
    let (mut s, _) = Save::begin(false, MINUTE);
    let list = watch(&mut s, &worlds(1, 1), 0, 60);
    assert_eq!(list, Some((20, say("list"))));
    let save = watch(&mut s, &worlds(1, 1), 20, 60);
    assert_eq!(save, Some((25, say(flush::SAVE_ALL))));
    s
}

#[test]
fn a_slow_vanilla_save_isnt_cut_off_in_the_one_that_was_asked_for_meanwhile() {
    let begin = || {
        let mut s = of_other_words();
        assert_eq!(s.logged(SAVED, at(26)), None, "the first of the two");
        s
    };
    let mut s = begin();
    assert_eq!(watch(&mut s, &worlds(2, 1), 26, 27), None);
    assert_eq!(s.logged(SAVED, at(28)), Some(say("list")));
    let it = Step::Saved(saved(at(26), "save-all", None));
    assert_eq!(watch(&mut s, &worlds(3, 1), 28, 60), Some((28, it.clone())));
    // Its word was enough before there was a second one to wait for.
    let mut s = begin();
    let step = (27..=60).find_map(|t| s.look(Some(worlds(2, t)), at(t)));
    assert_eq!(step, Some(it));
}

#[test]
fn a_server_of_other_words_has_to_write_its_world_for_each_of_two_saves() {
    let twice = |s: &mut Save, is_listed: bool| {
        let list = watch(s, &worlds(2, 2), 26, 60);
        assert_eq!(list, Some((31, say("list"))));
        if is_listed {
            assert_eq!(watch(s, &worlds(2, 2), 31, 32), None, "its `list` is known");
            s.logged(LISTED, at(32));
        }
        let save = watch(s, &worlds(2, 2), 31, 60).unwrap();
        assert_eq!(save.1, say(flush::SAVE_ALL));
    };
    let mut s = of_other_words();
    twice(&mut s, false);
    let (t, step) = watch(&mut s, &worlds(3, 2), 32, 60).unwrap();
    let Step::Saved(it) = step else { panic!("{step:?}") };
    assert_eq!((t, it.mechanism), (37, "save-all"));
    let why = it.instead.unwrap();
    assert!(
        why.contains("never said `Saved the game`") && why.contains("each of two"),
        "{why}"
    );
    assert!(why.ends_with("as it was when it was asked, 37 s ago"), "{why}");

    // One whose `list` is known says so when it is ready for the second.
    let (mut s, _) = begin(false, MINUTE);
    watch(&mut s, &worlds(1, 1), 0, 20);
    assert_eq!(watch(&mut s, &worlds(1, 1), 21, 24), None);
    s.logged(LISTED, at(25));
    let save = watch(&mut s, &worlds(1, 1), 25, 60);
    assert_eq!(save, Some((25, say(flush::SAVE_ALL))));
    twice(&mut s, true);

    // Once may have been a save of its own, just then: it doesn't know the command.
    let mut s = of_other_words();
    twice(&mut s, false);
    let (t, step) = watch(&mut s, &worlds(2, 2), 32, 60).unwrap();
    failed(Some(step));
    assert_eq!(t, 60);
    // Chunks alone, without `level.dat`, are no save.
    let mut s = of_other_words();
    let (t, step) = watch(&mut s, &worlds(1, 7), 26, 60).unwrap();
    failed(Some(step));
    assert_eq!(t, 60);
    // One that failed says so in some way.
    for no in [
        "java.io.IOException: No space left on device",
        "\tat Realm.save(Realm.java:9)",
    ] {
        let mut s = of_other_words();
        s.logged("[I]: Something is wrong", at(26));
        s.logged(no, at(26));
        let (t, step) = watch(&mut s, &worlds(2, 2), 26, 60).unwrap();
        let why = failed(Some(step));
        assert!(t == 60 && why.contains(no.trim_end()), "{why}");
    }
}

#[test]
fn one_save_of_many_worlds_is_not_two() {
    // Paper 1.21.11: a `level.dat` for each world, and somebody who takes 6 s over each.
    let after = |written: usize| {
        let file = |i: usize| {
            (
                format!("w{i}/level.dat").into(),
                (i64::from(i < written), 0, 9, 1),
            )
        };
        Worlds((0..5).map(file).collect())
    };
    // Without the plugin's command, and nothing is known of what it answers.
    let (mut s, _) = Save::begin(false, at(30));
    let mut asked = 1;
    let end = (0..=30).find_map(|t| {
        let now = s.needs_worlds(at(t)).then(|| after(1 + t as usize / 6));
        match s.look(now, at(t)) {
            Some(Step::Say(line)) => {
                asked += u32::from(line == flush::SAVE_ALL);
                None
            }
            step => step.map(|step| (t, step)),
        }
    });
    let (t, step) = end.unwrap();
    failed(Some(step));
    assert_eq!((t, asked), (30, 3));
}

#[test]
fn another_worlds_level_dat_may_be_the_first_saves_next_one() {
    let after = |a: i64, b: i64| {
        let file = |f: &str, at| (PathBuf::from(f), (at, 0, 9, 1));
        Worlds(BTreeMap::from([file("a/level.dat", a), file("b/level.dat", b)]))
    };
    let begin = || {
        let (mut s, _) = Save::begin(false, MINUTE);
        let save = watch(&mut s, &after(0, 0), 21, 60).and_then(|_| watch(&mut s, &after(0, 0), 21, 60));
        assert_eq!(save, Some((26, say(flush::SAVE_ALL))));
        assert_eq!(watch(&mut s, &after(1, 0), 26, 60), Some((31, say("list"))));
        let save = watch(&mut s, &after(1, 0), 32, 60).unwrap();
        assert_eq!(save.1, say(flush::SAVE_ALL));
        s
    };
    // Only the second of two saves writes a world again.
    let (t, step) = watch(&mut begin(), &after(1, 1), 33, 60).unwrap();
    failed(Some(step));
    assert_eq!(t, 60);
    let (t, step) = watch(&mut begin(), &after(2, 1), 33, 60).unwrap();
    assert!(t == 38 && matches!(step, Step::Saved(_)), "{t} {step:?}");
}

#[test]
fn it_waits_until_something_can_be_new() {
    let (mut s, _) = begin(true, MINUTE);
    assert_eq!((s.wait(at(0)), s.wait(at(15))), (at(20), at(5)));
    watch(&mut s, &worlds(1, 1), 20, 20);
    assert_eq!(s.wait(at(21)), at(39), "only an answer can be new");
    s.logged(LISTED, at(21));
    assert_eq!(s.wait(at(21)), LOOK_EVERY);
    watch(&mut s, &worlds(1, 1), 21, 21);
    assert_eq!(s.wait(at(22)), LOOK_EVERY);
    assert_eq!(s.wait(at(60)), Duration::ZERO);
    let (mut s, _) = begin(false, MINUTE);
    s.logged(SAVED, at(1));
    assert_eq!(s.wait(at(2)), at(58));
}

#[test]
fn a_worlds_files_are_those_beside_and_below_its_level_dat() {
    let d = tempfile::tempdir().unwrap();
    let put = |f: &str| {
        let f = d.path().join(f);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "x").unwrap();
    };
    for f in [
        "server.properties",
        "logs/latest.log",
        "plugins/spark/tmp/a.jfr",
        "world/level.dat",
        "world/dimensions/minecraft/overworld/region/r.0.0.mca",
        "worlds/two/level.dat",
        "a/b/c/level.dat",
        "a/b/c/region/r.0.0.mca",
        "1/2/3/4/level.dat",
    ] {
        put(f);
    }
    std::os::unix::fs::symlink(d.path().join("logs"), d.path().join("world/link")).unwrap();
    let w = Worlds::of(d.path());
    let files: Vec<_> =
        w.0.keys()
            .map(|p| p.strip_prefix(d.path()).unwrap().to_str().unwrap())
            .collect();
    let region = "world/dimensions/minecraft/overworld/region/r.0.0.mca";
    assert_eq!(
        files,
        [
            "a/b/c/level.dat",
            "a/b/c/region/r.0.0.mca",
            region,
            "world/level.dat",
            "world/link",
            "worlds/two/level.dat"
        ]
    );
    assert_eq!(w, Worlds::of(d.path()));

    std::fs::write(d.path().join(region), "xy").unwrap();
    let grown = Worlds::of(d.path());
    assert!(
        grown != w && grown.saved_since(&w).is_empty(),
        "a chunk is no save"
    );
    // As vanilla does: a new file in the place of the old one.
    std::fs::rename(
        d.path().join("server.properties"),
        d.path().join("world/level.dat"),
    )
    .unwrap();
    let written = Worlds::of(d.path()).saved_since(&w);
    assert_eq!(Vec::from_iter(written), [d.path().join("world/level.dat")]);
    assert_eq!(Worlds::of(&d.path().join("nothing")), Worlds::default());
}
