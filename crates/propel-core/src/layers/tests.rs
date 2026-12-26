use super::*;
use crate::recipe::Recipe;
use crate::resolved::{Resolution, ResolvedFile};
use std::cell::RefCell;

/// Plugins as a line each: `A 1`, or `A 2 after B,C before D provides E asks F has a.b prefix G early libraries
/// start afar 200M`; or a file, `A/config.yml 1`. The number is the version.
#[derive(Default)]
struct Jars(RefCell<BTreeMap<Sha256Hex, Jar>>);

#[derive(Default)]
struct Jar {
    info: PluginInfo,
    uses: Uses,
    is_from_afar: bool,
    bytes: u64,
}

impl super::Jars for Jars {
    fn info(&self, jar: &Sha256Hex) -> Result<PluginInfo, String> {
        let known = self.0.borrow().get(jar).map(|j| j.info.clone());
        known.filter(|i| i.name != "Odd").ok_or("no such jar".into())
    }
    fn uses(&self, jar: &Sha256Hex) -> Result<Uses, String> {
        Ok(self.0.borrow()[jar].uses.clone())
    }
    fn bytes(&self, file: &Sha256Hex) -> u64 {
        self.0.borrow().get(file).map_or(1, |j| j.bytes)
    }
    fn is_from_afar(&self, jar: &Sha256Hex) -> bool {
        self.0.borrow()[jar].is_from_afar
    }
}

const PAPER: &str = "[server]\ntype = \"paper@26.3\"\neula = true\n";

impl Jars {
    fn recipe(&self, more: &str, lines: &[&str]) -> ResolvedRecipe {
        let mut res = Resolution::paper(273, Sha256Hex::of(b"paper"));
        let mut text = format!("{PAPER}{more}\n");
        for line in lines {
            let sha256 = Sha256Hex::of(line.as_bytes());
            let mut words = line.split(' ');
            let name = words.next().unwrap();
            if name.contains(['/', '.']) {
                let dest = if name.contains("yml") && !name.contains('/') {
                    name.to_owned()
                } else {
                    format!("plugins/{name}")
                };
                text.push_str(&format!("[[files]]\nsrc = \"x\"\ndest = \"{dest}\"\n"));
                res.files.push(ResolvedFile { dest, sha256 });
                continue;
            }
            let mut jar = Jar {
                bytes: 1,
                ..Jar::default()
            };
            let info = &mut jar.info;
            info.name = name.into();
            let (mut asks, mut has) = (Vec::new(), Vec::new());
            words.next();
            while let Some(w) = words.next() {
                let mut names = || words.next().unwrap().split(',').map(plugin_key).collect();
                match w {
                    "after" => info.after = names(),
                    "before" => info.before = names(),
                    "provides" => info.provides = names(),
                    "asks" => asks = names(),
                    "has" => has = names(),
                    "prefix" => info.prefix = words.next().map(str::to_owned),
                    "early" => info.is_early = true,
                    "libraries" => info.has_libraries = true,
                    "start" => info.needs_start = Some("it says so".into()),
                    "afar" => jar.is_from_afar = true,
                    size => jar.bytes = size.strip_suffix('M').unwrap().parse::<u64>().unwrap() << 20,
                }
            }
            jar.uses = Uses::known(asks, has);
            self.0.borrow_mut().insert(sha256, jar);
            let dest = format!("plugins/{name}.jar");
            res.plugins.push(ResolvedFile { dest, sha256 });
        }
        ResolvedRecipe::new(&Recipe::from_toml(&text, None).unwrap(), &res).unwrap()
    }

    fn plugins(&self, lines: &[&str]) -> Plugins {
        Plugins::of(&self.recipe("", lines), self).unwrap()
    }

    fn base(&self, id: &str, lines: &[&str]) -> Base {
        Base {
            id: id.into(),
            recipe_hash: self.recipe("", lines).recipe_hash(),
            plugins: self.plugins(lines),
            shared: Vec::new(),
        }
    }

    /// What is remembered after one build with each of these plugins.
    fn after(&self, builds: &[&[&str]]) -> Record {
        let mut r = Record::default();
        for b in builds {
            r.built(&self.plugins(b), Some(&off(&[])), at(0));
        }
        r
    }
}

fn at(s: i64) -> Timestamp {
    Timestamp::from_second(s).unwrap()
}

/// What a base of some server says that is without these plugins.
pub(crate) fn a_base(without: &[&str]) -> BaseOf {
    BaseOf {
        server: Digest([1; 32]),
        with: Vec::new(),
        without: without.iter().map(|n| (*n).to_owned()).collect(),
        at_ready: false,
        log_ready: 0,
        shared: Vec::new(),
    }
}

/// `base+Late,Plugins` or `reason: detail`, then the plugins that a base is wanted without.
fn said(now: &Plugins, c: &Choice) -> (String, String) {
    let how = match &c.how {
        Ok(l) => format!("{}+{}", l.base.id, now.names(&l.late).join(",")),
        Err(w) => format!("{}: {}", w.reason.as_str(), w.detail),
    };
    let wanted = c.wanted.as_ref();
    (how, wanted.map(|w| now.names(w).join(",")).unwrap_or_default())
}

#[test]
fn what_is_late_and_which_base_is_wanted() {
    let j = Jars::default();
    let mut changed_once: Vec<&[&str]> = vec![&["A 1", "B 1"]; 7];
    changed_once[0] = &["A 0", "B 1"];
    // (the builds before, the bases there are, what is built now, how, the plugins a base is wanted without)
    type Case<'a> = (
        &'a [&'a [&'a str]],
        &'a [&'a [&'a str]],
        &'a [&'a str],
        &'a str,
        &'a str,
    );
    let cases: &[Case<'_>] = &[
        // The first build, and one without a change.
        (&[], &[], &["A 1"], "first_build: ", ""),
        (
            &[&["A 1"]],
            &[],
            &["A 1"],
            "no_base: no snapshot that a build could start from has",
            "",
        ),
        // The second is whole and wants a base, the third has one.
        (
            &[&["A 1", "B 1"]],
            &[],
            &["A 2", "B 1"],
            "no_base: there is no snapshot without A yet",
            "A",
        ),
        (&[&["A 1", "B 1"]], &[&["B 1"]], &["A 2", "B 1"], "base0+A", ""),
        // Whoever loads after it is late too, and whom it goes before; not whom it needs.
        (
            &[&["A 1", "B 1 after A", "C 1 after B", "D 1"]],
            &[&["D 1"]],
            &["A 2", "B 1 after A", "C 1 after B", "D 1"],
            "base0+A,B,C",
            "",
        ),
        (
            &[&["A 1", "B 1 after A"]],
            &[&["A 1"]],
            &["A 1", "B 2 after A"],
            "base0+B",
            "",
        ),
        (
            &[&["A 1 before C", "C 1"]],
            &[&["C 1"]],
            &["A 2 before C", "C 1"],
            "no_base",
            "A,C",
        ),
        (
            &[&["A 1 provides Old", "B 1 after Old"]],
            &[&["B 1 after Old"]],
            &["A 2 provides Old", "B 1 after Old"],
            "no_base",
            "A,B",
        ),
        // A changed file of a plugin is a change of it, as is one that is gone.
        (
            &[&["A 1", "A/config.yml 1", "B 1"]],
            &[&["B 1"]],
            &["A 1", "A/config.yml 2", "B 1"],
            "base0+A",
            "",
        ),
        (
            &[&["A 1", "A/config.yml 1", "B 1"]],
            &[],
            &["A 1", "B 1"],
            "no_base: there is no snapshot without A",
            "A",
        ),
        // A file that is nobody's is in the base as it is, or there is none.
        (
            &[&["A 1", "Else/x.txt 1"]],
            &[&["Else/x.txt 1"]],
            &["A 2", "Else/x.txt 1"],
            "base0+A",
            "",
        ),
        (
            &[&["A 1", "Else/x.txt 1"]],
            &[&["Else/x.txt 1"]],
            &["A 2", "Else/x.txt 2"],
            "plugin_files: ",
            "",
        ),
        // A new plugin, and one that is gone.
        (&[&["B 1"]], &[&["B 1"]], &["B 1", "New 1"], "base0+New", ""),
        (&[&["A 1", "B 1"]], &[&["B 1"]], &["B 1"], "base0+", ""),
        (&[&["A 1", "B 1"]], &[&["B 1"]], &["A 1"], "no_base", ""),
        // One that keeps changing stays out of a new base while it does.
        (
            &[&["A 1", "B 1"], &["A 2", "B 1"]],
            &[&["B 1"]],
            &["A 2", "B 2"],
            "no_base",
            "A,B",
        ),
        (&changed_once, &[&["B 1"]], &["A 1", "B 2"], "no_base", "B"),
        // The base that leaves the fewest to load. One that works is good enough while no more than two are
        // loaded for nothing.
        (
            &[&["A 1", "B 1"]],
            &[&[], &["B 1"], &["A 1"]],
            &["A 2", "B 1"],
            "base1+A",
            "",
        ),
        (&changed_once, &[&[]], &["A 2", "B 1"], "base0+A,B", ""),
        (
            &[&["A 1", "B 1", "C 1", "D 1"]],
            &[&["D 1"]],
            &["A 2", "B 1", "C 1", "D 1"],
            "base0+A,B,C",
            "",
        ),
        (
            &[&["A 1", "B 1", "C 1", "D 1"]],
            &[&[]],
            &["A 2", "B 1", "C 1", "D 1"],
            "base0+A,B,C,D",
            "A",
        ),
        // One that needs a start stays in the base, with whom it loads after.
        (
            &[&["A 1", "S 1 start"]],
            &[&["A 1"]],
            &["A 1", "S 2 start"],
            "needs_start: S: it says so",
            "",
        ),
        (
            &[&["A 1", "S 1 start after A"]],
            &[],
            &["A 2", "S 1 start after A"],
            "needs_start: S: it says so",
            "",
        ),
        (
            &[&["A 1", "S 1 start"], &["A 1", "S 2 start"]],
            &[],
            &["A 2", "S 2 start"],
            "no_base",
            "A",
        ),
        // Nor is there a point in a base while that keeps changing.
        (
            &[&["A 1", "S 1 start"]],
            &[],
            &["A 2", "S 2 start"],
            "needs_start",
            "",
        ),
        // A bake's network is for those that may want it.
        (
            &[&["A 1 afar"]],
            &[&[]],
            &["A 2 afar"],
            "needs_bake: A may download",
            "",
        ),
        (&[&["A 1"]], &[&[]], &["A 2 libraries"], "needs_bake", ""),
        // Nor is one loaded into a server that shows its code asking for it: what it found isn't there then.
        (
            &[&["A 1 provides Old", "B 1 asks Old", "C 1"]],
            &[&["C 1"], &["B 1 asks Old", "C 1"]],
            &["A 2 provides Old", "B 1 asks Old", "C 1"],
            "base0+A,B",
            "",
        ),
        (
            &[&["A 1", "B 1 asks A", "S 1 start asks B"]],
            &[],
            &["A 2", "B 1 asks A", "S 1 start asks B"],
            "needs_start: S: it says so, and it comes after A",
            "",
        ),
        // What a running server takes has a limit, for one and for all.
        (
            &[&["A 1"]],
            &[&[]],
            &["A 2 200M"],
            "too_big: A is 200 MiB in 1 files",
            "",
        ),
        (
            &[&["A 1", "B 1"]],
            &[&[]],
            &["A 2 100M", "B 2 100M"],
            "too_big: A, B are",
            "",
        ),
    ];
    for (i, (before, bases, now, how, wanted)) in cases.iter().enumerate() {
        let bases: Vec<Base> = bases
            .iter()
            .enumerate()
            .map(|(i, b)| j.base(&format!("base{i}"), b))
            .collect();
        let now = j.plugins(now);
        let (h, w) = said(&now, &choose(&now, &j.after(before), &bases, at(0)));
        let is_layered = how.starts_with("base");
        assert!(
            if is_layered { h == *how } else { h.starts_with(how) },
            "case {i}: {h}"
        );
        assert_eq!(w, *wanted, "case {i}: {h}");
    }
}

fn keys(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

/// How a server ran where these plugins were off.
fn off(names: &[&str]) -> Ran {
    Ran {
        off: keys(names),
        ..Ran::default()
    }
}

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// What a build of `now` says of `record`, with these bases, at `t`.
fn how(now: &Plugins, record: &Record, bases: &[Base], t: i64) -> String {
    said(now, &choose(now, record, bases, at(t))).0
}

/// How long nothing is tried again, from the first time that it doesn't work to the sixth in a row.
const LASTS: [i64; 6] = [HOUR, 2 * HOUR, 4 * HOUR, 8 * HOUR, 16 * HOUR, DAY];

#[test]
fn what_failed_is_tried_again_and_again_but_less_and_less() {
    let j = Jars::default();
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let bases = [j.base("base0", &["B 1"]), j.base("base1", &[])];
    let now = j.plugins(&["A 2", "B 1"]);
    assert_eq!(how(&now, &record, &bases, 0), "base0+A");
    let fails = |record: &mut Record, now: &Plugins, fault, t| {
        record.failed(
            now,
            &keys(&["a"]),
            None,
            &[],
            "it threw",
            fault,
            false,
            Some(&keys(&[])),
            at(t),
        );
    };

    let mut t = 0;
    for (i, lasts) in LASTS.into_iter().chain([DAY]).enumerate() {
        fails(&mut record, &now, Fault::Failed, t);
        let why = "failed_before: A isn't loaded into a running server for now. The last time: it threw";
        assert_eq!(how(&now, &record, &bases, t + lasts - 1), why, "time {i}");
        assert_eq!(how(&now, &record, &bases, t + lasts), "base0+A", "time {i}");
        t += lasts;
    }
    // Once it works, nothing is left of that.
    record.loaded(&now, &keys(&["a"]));
    assert!(record.trouble.is_empty());
    fails(&mut record, &now, Fault::Failed, t);
    assert_eq!(how(&now, &record, &bases, t + HOUR), "base0+A");
    // Nor after a day without a try.
    fails(&mut record, &now, Fault::Failed, t + 2 * DAY);
    assert_eq!(how(&now, &record, &bases, t + 2 * DAY + HOUR), "base0+A");
}

#[test]
fn the_first_time_is_about_a_version_and_the_second_about_the_plugin() {
    let j = Jars::default();
    let bases = [j.base("base0", &["B 1"])];
    let [one, two, three] = ["A 1", "A 2", "A 3"].map(|a| j.plugins(&[a, "B 1"]));
    let failed = |record: &mut Record, now: &Plugins, fault, t| {
        record.failed(
            now,
            &keys(&["a"]),
            Some("A"),
            &[],
            "no",
            fault,
            false,
            Some(&keys(&[])),
            at(t),
        );
    };
    let is_layered = |record: &Record, now: &Plugins, t| how(now, record, &bases, t) == "base0+A";

    // A mistake in one version: the next is tried at once.
    let mut record = j.after(&[&["A 0", "B 1"]]);
    failed(&mut record, &one, Fault::Failed, 0);
    assert!(!is_layered(&record, &one, 1) && is_layered(&record, &two, 1));
    // It fails too, so whoever builds the third isn't kept waiting for that as well.
    failed(&mut record, &two, Fault::Failed, 1);
    assert!(!is_layered(&record, &three, 2 * HOUR) && is_layered(&record, &three, 2 * HOUR + 1));

    // What it does as the server's running already, whichever version it is.
    let mut record = j.after(&[&["A 0", "B 1"]]);
    failed(&mut record, &one, Fault::Unfit, 0);
    assert!(!is_layered(&record, &two, HOUR - 1) && is_layered(&record, &two, HOUR));
}

/// Two that want the same command: what one of them didn't do says nothing of it without the other one.
#[test]
fn what_is_between_two_plugins_is_over_with_one_of_them() {
    let j = Jars::default();
    let bases = [
        j.base("base0", &["B 1", "C 1"]),
        j.base("base1", &["B 2", "C 1"]),
        j.base("base2", &["C 1"]),
    ];
    let failed = |record: &mut Record, lines: &[&str], beside: &[&str], t| {
        let beside: Vec<_> = beside.iter().map(|&n| n.to_owned()).collect();
        let (now, a) = (j.plugins(lines), keys(&["a"]));
        let why = "A took the command /x from B";
        record.failed(
            &now,
            &a,
            Some("A"),
            &beside,
            why,
            Fault::Unfit,
            false,
            None,
            at(t),
        );
    };
    let how = |record: &Record, lines: &[&str], t| how(&j.plugins(lines), record, &bases, t);
    let held = "failed_before: A isn't loaded into a running server for now. The last time: A took the command /x from B";

    let mut record = j.after(&[&["A 1", "B 1", "C 1"]]);
    failed(&mut record, &["A 2", "B 1", "C 1"], &["A", "B"], 0);
    assert_eq!(how(&record, &["A 3", "B 1", "C 1"], 1), held);
    assert_eq!(how(&record, &["A 3", "C 1"], 1), "base2+A");
    // Another version of B may do otherwise, and is tried once.
    assert_eq!(how(&record, &["A 2", "B 2", "C 1"], 1), "base1+A");
    assert_eq!(how(&record, &["A 2", "B 1", "C 1"], 1), held, "as it was");
    // It does the same. Then no other one is, for two hours.
    failed(&mut record, &["A 2", "B 2", "C 1"], &["A", "B"], 1);
    for b in ["B 1", "B 2"] {
        assert_eq!(how(&record, &["A 3", b, "C 1"], 2 * HOUR), held, "beside {b}");
    }
    assert_eq!(how(&record, &["A 3", "B 2", "C 1"], 2 * HOUR + 1), "base1+A");
    assert_eq!(how(&record, &["A 3", "C 1"], 2), "base2+A", "B is gone");
    // That was that: what comes after it is the first time again, and beside one version.
    failed(&mut record, &["A 2", "C 1"], &["A", "C"], 2);
    assert_eq!(record.trouble["late a"].times, 1);
    failed(&mut record, &["A 2", "B 1", "C 1"], &["A", "B"], 2);
    assert_eq!(
        how(&record, &["A 3", "B 2", "C 1"], 3),
        "base1+A",
        "it is the first time with B"
    );
    // Nobody else has a part in it.
    failed(&mut record, &["A 2", "B 2", "C 1"], &["A"], 2 * HOUR);
    assert_eq!(how(&record, &["A 3", "C 1"], 2 * HOUR + 1), held);

    // That A is loaded well without B, as in another recipe of the server, says nothing of the two together.
    let mut record = j.after(&[&["A 1", "B 1", "C 1"]]);
    failed(&mut record, &["A 2", "B 1", "C 1"], &["A", "B"], 0);
    record.loaded(&j.plugins(&["A 3", "C 1"]), &keys(&["a"]));
    assert_eq!(how(&record, &["A 4", "B 1", "C 1"], 1), held);
    record.loaded(&j.plugins(&["A 4", "B 2", "C 1"]), &keys(&["a"]));
    assert!(record.trouble.is_empty());
}

/// The trouble that it had with another plugin before says nothing of its own versions.
#[test]
fn the_first_failure_of_a_plugins_own_holds_that_version_alone() {
    let j = Jars::default();
    let bases = [j.base("base0", &["B 1"]), j.base("base1", &["B 2"])];
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let pair = ["A".to_owned(), "B".to_owned()];
    let fails = |record: &mut Record, lines: &[&str], beside: &[String], fault, t| {
        let (now, a) = (j.plugins(lines), keys(&["a"]));
        record.failed(&now, &a, Some("A"), beside, "no", fault, false, None, at(t));
        ["A 4", "A 5", "A 6"].map(|a| how(&j.plugins(&[a, "B 2"]), record, &bases, t + 1) != "base1+A")
    };
    assert_eq!(
        fails(&mut record, &["A 3", "B 1"], &pair, Fault::Unfit, 0),
        [false; 3]
    );
    assert_eq!(
        fails(&mut record, &["A 4", "B 2"], &[], Fault::Failed, 1),
        [true, false, false]
    );
    assert_eq!(
        fails(&mut record, &["A 5", "B 2"], &[], Fault::Failed, 2),
        [true; 3]
    );
    // Nor does it start again with each failure that the other one has a part in.
    let mut record = j.after(&[&["A 1", "B 2"]]);
    for (a, held) in [("A 4", [true, false, false]), ("A 5", [true; 3])] {
        assert_eq!(fails(&mut record, &[a, "B 2"], &pair, Fault::Failed, 0), held);
    }
}

/// Of a plugin whose work had no end the next version may be done after a while, and then has to be.
#[test]
fn work_without_an_end_is_of_a_version_and_of_the_plugin_once_two_are_like_that() {
    let j = Jars::default();
    let [v1, v2, v3] = ["A 1", "A 2", "A 3"].map(|a| j.plugins(&[a, "B 1"]));
    let mut record = Record::default();
    let lasts = |record: &Record, now, until| {
        record.is_endless(now, "a", at(until - 1)) && !record.is_endless(now, "a", at(until))
    };
    record.work_ends(&v1, "a", false, at(0));
    assert!(lasts(&record, &v1, HOUR) && !record.is_endless(&v2, "a", at(0)));
    assert!(!record.is_endless(&v1, "b", at(0)) && record.was_endless("a") && !record.was_endless("b"));
    // The same one again says nothing of others.
    record.work_ends(&v1, "a", false, at(HOUR));
    assert!(lasts(&record, &v1, 3 * HOUR) && !record.is_endless(&v2, "a", at(HOUR)));
    record.work_ends(&v2, "a", false, at(HOUR));
    assert!(lasts(&record, &v3, 5 * HOUR));
    // And so it stays, whichever is waited for in vain next.
    record.work_ends(&v2, "a", false, at(5 * HOUR));
    assert!(lasts(&record, &v3, 13 * HOUR));
    // That it is loaded late has nothing to do with it.
    record.loaded(&v3, &keys(&["a"]));
    assert!(record.is_endless(&v3, "a", at(5 * HOUR)));
    record.work_ends(&v3, "a", true, at(5 * HOUR));
    assert!(record.trouble.is_empty());
    // What was long ago isn't one more in a row.
    record.work_ends(&v1, "a", false, at(0));
    record.work_ends(&v2, "a", false, at(HOUR + 24 * HOUR));
    assert!(!record.is_endless(&v3, "a", at(25 * HOUR)));
}

/// Whether it still is after the next start, beside another version of whatever else there is, only that shows.
#[test]
fn as_long_as_a_plugin_is_off_after_a_start_every_build_is_whole() {
    let j = Jars::default();
    let bases = [j.base("base0", &["B 1"]), j.base("base1", &["A 2"])];
    let now = j.plugins(&["A 2", "B 1"]);
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let a = keys(&["a"]);
    // It didn't do in a base, and then the whole build showed that it had nothing to do with that.
    record.failed(
        &now,
        &a,
        None,
        &[],
        "it threw",
        Fault::Failed,
        false,
        Some(&a),
        at(0),
    );
    record.built(&now, Some(&off(&["a"])), at(0));
    assert!(record.trouble.is_empty());
    let c = choose(&now, &record, &bases, at(1));
    let why = "plugin_off: A was off after the last start, and only another one shows whether it still is";
    assert_eq!(said(&now, &c), (why.into(), String::new()));
    let other = |lines: &[&str]| how(&j.plugins(lines), &record, &bases, 1);
    assert_eq!(other(&["A 2", "B 2"]), why);
    assert_eq!(
        other(&["A 2", "B 1", "C 1"]),
        why,
        "beside others it isn't known either"
    );
    // Its next version may run, and a server without it has no more to do with it.
    assert_eq!(other(&["A 3", "B 1"]), "base0+A");
    assert_eq!(other(&["B 1"]), "base0+");
    // That it is to be tried again changes nothing about what a start gave.
    record.forget_trouble();
    assert_eq!(how(&now, &record, &bases, 1), why);

    // B had a mistake that kept A from running. The next start shows it, and then it is over.
    record.built(&j.plugins(&["A 2", "B 2"]), Some(&off(&[])), at(1));
    let next = j.plugins(&["A 2", "B 3"]);
    assert_eq!(how(&next, &record, &bases, 1), "base1+B");
    // The other recipe of this server had it off last, but that isn't what this one's last start showed.
    record.built(&j.plugins(&["A 2", "B 2", "C 1"]), Some(&off(&["a"])), at(1));
    assert_eq!(how(&next, &record, &bases, 1), "base1+B");
    assert!(how(&j.plugins(&["A 2", "D 1"]), &record, &bases, 1).starts_with("plugin_off"));
}

#[test]
fn how_a_plugin_ran_is_known_of_each_version_and_beside_the_same_others() {
    let j = Jars::default();
    let now = j.plugins(&["A 2", "B 1"]);
    let (line_up, mut record) = (now.line_up(), j.after(&[&["A 1", "B 1"]]));
    record.built(&now, Some(&off(&["a"])), at(0));
    assert_eq!(record.ran(&line_up, &now, "a"), Some(false));
    assert_eq!(record.ran(&line_up, &now, "b"), Some(true));
    let other = j.plugins(&["A 3", "B 1", "C 1"]);
    assert_eq!(record.ran(&line_up, &other, "a"), None);
    assert_eq!(record.ran(&other.line_up(), &other, "b"), None);
    record.built(&other, Some(&off(&[])), at(1));
    assert_eq!(record.ran(&line_up, &now, "b"), Some(true), "what is known stays");
    // Nobody looked: what is known of these versions still holds.
    record.built(&other, None, at(1));
    assert_eq!(record.ran(&other.line_up(), &other, "a"), Some(true));
    // Of so many sets of plugins, and of others no more.
    for i in 0..RUNS_KEPT {
        assert_eq!(record.ran(&other.line_up(), &other, "a"), Some(true), "{i}");
        record.built(&j.plugins(&[&format!("X{i} 1")]), Some(&off(&[])), at(1));
    }
    assert_eq!(record.ran(&other.line_up(), &other, "a"), None);
    assert_eq!(record.runs.len(), RUNS_KEPT);
}

/// Which of them is first, and by what way each has it, may be otherwise in the next version, or beside others.
#[test]
fn whose_a_shared_command_is_only_a_start_of_the_same_plugins_says() {
    let j = Jars::default();
    let shared = |has: &str, how: &str| Shared {
        command: "x".into(),
        has: has.into(),
        of: [("A".into(), how.into()), ("B".into(), "declared".into())].into(),
    };
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let next = j.plugins(&["A 2", "B 1"]);
    assert_eq!(record.gave(&next, &shared("A", "declared")), None);
    assert!(record.shared(&next).is_empty());
    let ran = Ran {
        shared: vec![shared("B", "declared")],
        ..Ran::default()
    };
    record.built(&j.plugins(&["A 1", "B 1"]), Some(&ran), at(0));
    assert_eq!(record.gave(&next, &shared("A", "declared")), Some("B"));
    assert_eq!(record.gave(&next, &shared("B", "declared")), Some("B"));
    assert_eq!(record.gave(&next, &shared("B", "alias")), None);
    let of_others = j.plugins(&["A 1", "B 1", "C 1"]);
    assert_eq!(record.gave(&of_others, &shared("B", "declared")), None);
    assert_eq!(record.shared(&next), ran.shared);
    assert!(record.shared(&of_others).is_empty());
    // What a store keeps has it too.
    let kept: Record = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
    assert_eq!(kept, record);
}

#[test]
fn a_server_that_takes_no_plugins_is_built_whole_and_gets_no_base() {
    let j = Jars::default();
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let (now, bases) = (j.plugins(&["A 2", "B 1"]), [j.base("base0", &["B 1"])]);
    record.takes_none("it has no CraftServer", at(0));
    let c = choose(&now, &record, &bases, at(1));
    let why = "server_type: this server takes no plugins once it runs: it has no CraftServer";
    assert_eq!(said(&now, &c), (why.into(), String::new()));
    assert_eq!(how(&now, &record, &bases, HOUR), "base0+A", "another version may");
}

/// Whether a player can join is no matter of the plugins, so it changes nothing of what is loaded into what.
#[test]
fn a_server_that_no_player_can_join_gets_no_visit_for_a_while() {
    let j = Jars::default();
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let (now, bases) = (j.plugins(&["A 2", "B 1"]), [j.base("base0", &["B 1"])]);
    let mut r = crate::resolved::tests::resolved(&crate::recipe::tests::spec_example());
    r.snapshot.warmup_join = true;
    r.snapshot.warmup_join_required = false;
    assert_eq!(record.no_visit(&r, at(0)), None);
    record.unvisited("kicked", true, at(0));
    assert_eq!(record.no_visit(&r, at(1)), Some("kicked"));
    assert_eq!(how(&now, &record, &bases, 1), "base0+A");
    let kept: Record = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
    assert_eq!(kept.no_visit(&r, at(1)), Some("kicked"));
    // The recipe asks for it, or for none.
    for (is_on, is_required) in [(true, true), (false, false)] {
        let mut r = r.clone();
        (r.snapshot.warmup_join, r.snapshot.warmup_join_required) = (is_on, is_required);
        assert_eq!(record.no_visit(&r, at(1)), None);
    }
    // It is tried again after an hour, then after two, at once with `--force`, and always once it worked.
    assert_eq!(record.no_visit(&r, at(HOUR)), None);
    record.unvisited("kicked", true, at(HOUR));
    assert_eq!(record.no_visit(&r, at(2 * HOUR)), Some("kicked"));
    assert_eq!(record.no_visit(&r, at(3 * HOUR)), None);
    let mut forced = record.clone();
    forced.forget_trouble();
    record.visited(true, at(HOUR));
    for r1 in [&forced, &record] {
        assert_eq!(r1.no_visit(&r, at(2 * HOUR)), None);
    }
}

/// A build an edit, and each fails the same way: that is one thing to know, not one more each time.
#[test]
fn a_visit_that_fails_again_while_that_is_known_holds_nothing_back_for_longer() {
    let mut r = crate::resolved::tests::resolved(&crate::recipe::tests::spec_example());
    r.snapshot.warmup_join = true;
    r.snapshot.warmup_join_required = false;
    let mut record = Record::default();
    for t in 0..6 {
        record.unvisited("kicked", true, at(t));
    }
    assert!(record.is_unvisited(at(HOUR - 1)) && !record.is_unvisited(at(HOUR)));
    // What it says and what it costs is as it was last. If it costs nothing, it is tried.
    record.unvisited("banned", false, at(10));
    assert!(record.is_unvisited(at(11)));
    assert_eq!(record.no_visit(&r, at(11)), None);
    record.unvisited("stuck", true, at(12));
    assert_eq!(record.no_visit(&r, at(13)), Some("stuck"));
    assert!(!record.is_unvisited(at(HOUR)));
    // The next recipe's plugins may still turn the player away. Once it is over, they are tried as any others.
    let mut whole = record.clone();
    whole.visited(true, at(14));
    record.visited(false, at(14));
    assert!(record.is_unvisited(at(15)) && !whole.is_unvisited(at(15)));
    record.visited(false, at(HOUR));
    record.unvisited("kicked", true, at(HOUR));
    assert!(!record.is_unvisited(at(2 * HOUR)));
}

/// A build with `--fail-on-log` finds a line in a base that no other build minds.
#[test]
fn what_one_build_looks_for_in_the_log_holds_back_no_other() {
    let j = Jars::default();
    let bases = [j.base("base0", &["B 1"]), j.base("base1", &[])];
    let now = j.plugins(&["A 2", "B 1"]);
    let hash = bases[0].recipe_hash.to_string();
    let (its, others) = (Some(Digest([1; 32])), Some(Digest([2; 32])));
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let said = |record: &Record, looks_for| {
        let mut r = record.clone();
        r.look_for(looks_for);
        how(&now, &r, &bases, 1)
    };
    record.look_for(its);
    record.broken(&hash, "the server logged: SEVERE", true, at(0));
    for (looks_for, expected) in [(None, "base0+A"), (others, "base0+A"), (its, "base1+A,B")] {
        assert_eq!(said(&record, looks_for), expected, "{looks_for:?}");
    }
    let a = keys(&["a"]);
    record.failed(
        &now,
        &a,
        None,
        &[],
        "the server logged: SEVERE",
        Fault::Failed,
        true,
        None,
        at(0),
    );
    for (looks_for, expected) in [(None, "base0+A"), (others, "base0+A")] {
        assert_eq!(said(&record, looks_for), expected, "{looks_for:?}");
    }
    assert!(said(&record, its).starts_with("failed_before: A isn't loaded"));
    // Nor does it end what has nothing to do with it.
    record.failed(&now, &a, None, &[], "it threw", Fault::Failed, false, None, at(0));
    record.look_for(others);
    record.loaded(&now, &a);
    assert_eq!(said(&record, None), "base0+A");
    assert!(said(&record, its).starts_with("failed_before: A isn't loaded"));
}

/// A clock that was days ahead, and then was set.
#[test]
fn trouble_from_a_time_to_come_is_over() {
    let j = Jars::default();
    let bases = [j.base("base0", &["B 1"])];
    let now = j.plugins(&["A 2", "B 1"]);
    let mut record = j.after(&[&["A 1", "B 1"]]);
    record.failed(
        &now,
        &keys(&["a"]),
        None,
        &[],
        "no",
        Fault::Failed,
        false,
        None,
        at(9 * DAY),
    );
    assert!(how(&now, &record, &bases, 9 * DAY).starts_with("failed_before"));
    assert_eq!(how(&now, &record, &bases, DAY), "base0+A");
    // Nor was that the first time of a row.
    record.failed(
        &now,
        &keys(&["a"]),
        None,
        &[],
        "no",
        Fault::Failed,
        false,
        None,
        at(DAY),
    );
    assert_eq!(how(&now, &record, &bases, DAY + HOUR), "base0+A");
}

#[test]
fn whose_a_line_of_the_log_is() {
    let j = Jars::default();
    let p = j.plugins(&[
        "Shop 1 prefix ShopPro has com.shop,com.shop.db",
        "ShopAddon 1 has com.addon",
        "Vault 1 has com.vault,shaded.hikari",
        "Eco 1 has shaded.hikari",
    ]);
    for (entry, whose) in [
        ("[12:00:00 WARN]: [ShopPro] no answer", "shop"),
        ("[12:00:00 WARN]: [Vault] Shop gave no answer", "vault"),
        ("[12:00:00 WARN]: [com.shop.db.Pool] no answer", "shop"),
        ("[12:00:00 WARN]: [shaded.hikari.Pool] no answer", "eco vault"),
        ("[12:00:00 WARN]: [STDERR] no answer", ""),
        (
            "[12:00:00 ERROR]: Error occurred while enabling ShopAddon v1 (Is it up to date?)",
            "shopaddon",
        ),
        ("[12:00:00 ERROR]: Could not pass event X to Eco v1.0", "eco"),
        (
            "[12:00:00 WARN]: Exception in thread \"Thread-9\" java.net.UnknownHostException: x",
            "",
        ),
        (
            "[12:00:00 WARN]: java.net.UnknownHostException: x\n\tat java.base/java.net.Socket.connect(Socket.java:1)\n\t\
             at Vault.jar//com.vault.Net.get(Net.java:5)\n\tat Shop.jar//com.shop.Shop.run(Shop.java:7)",
            "vault",
        ),
        ("", ""),
    ] {
        let lines: Vec<String> = entry.lines().map(str::to_owned).collect();
        let its: Vec<_> = p.logged_by(&lines).into_iter().collect();
        assert_eq!(its.join(" "), whose, "{entry}");
    }
}

/// Its `plugin.yml` doesn't say so, nor does its code, but Shop turns itself off where there is no Vault.
#[test]
fn a_plugin_that_is_off_without_a_late_one_is_late_with_it() {
    let j = Jars::default();
    let lines = ["Vault 1", "Shop 1", "B 1"];
    let mut record = j.after(&[&lines]);
    let now = j.plugins(&["Vault 2", "Shop 1", "B 1"]);
    let first = choose(&now, &record, &[], at(0));
    assert_eq!(first.wanted, Some(keys(&["vault"])));

    let base = j.plugins(&["Shop 1", "B 1"]);
    let runs = |name: &str| LoadedPlugin {
        name: name.into(),
        version: "1".into(),
    };
    assert_eq!(base.off(&[runs("b"), runs("shop"), runs("Else")]), keys(&[]));
    let off = base.off(&[runs("B")]);
    assert_eq!(off, keys(&["shop"]));
    assert_eq!(record.ran(&now.line_up(), &base, "shop"), Some(true));
    record.off(&base, &off, &keys(&["vault"]), "Shop was off", at(0));
    let next = choose(&now, &record, &[], at(0));
    assert_eq!(next.wanted, Some(keys(&["shop", "vault"])));
    // Not even one that is there is used as it was.
    let bases = [j.base("old", &["Shop 1", "B 1"]), j.base("new", &["B 1"])];
    assert!(how(&now, &record, &bases[..1], 0).starts_with("no_base"));
    assert_eq!(how(&now, &record, &bases, 0), "new+Shop,Vault");
    // It is that version's, and for a while: maybe it had been a database that didn't answer.
    let shop = j.plugins(&["Vault 2", "Shop 2", "B 1"]);
    let old = [j.base("old", &["Shop 2", "B 1"])];
    assert_eq!(how(&shop, &record, &old, 0), "old+Vault");
    assert_eq!(how(&now, &record, &bases[..1], HOUR), "old+Vault");
    // Another that it was off without comes to it; a base that shows it running takes that away again.
    record.off(&base, &off, &keys(&["b"]), "Shop was off", at(1));
    let without = |r: &Record| r.trouble.get("base shop").map(|u| u.without.clone());
    assert_eq!(without(&record), Some(keys(&["b", "vault"])));
    record.made("hash", &base, &keys(&["vault"]));
    assert_eq!(without(&record), Some(keys(&["b"])));
    record.made("hash", &base, &keys(&["b"]));
    assert_eq!(without(&record), None);
}

#[test]
fn a_base_that_doesnt_do_is_left_alone_for_a_while() {
    let j = Jars::default();
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let bases = [j.base("base0", &["B 1"]), j.base("base1", &[])];
    let now = j.plugins(&["A 2", "B 1"]);
    record.broken("base0", "gone", false, at(0));
    assert_eq!(how(&now, &record, &bases, 1), "base1+A,B");
    assert_eq!(how(&now, &record, &bases, HOUR), "base0+A");
    // Nor is another made at once of the recipe that one couldn't be made of, until one is.
    let hash = bases[0].recipe_hash.to_string();
    record.broken(&hash, "too slow", false, at(HOUR));
    assert_eq!(how(&now, &record, &bases, HOUR), "base1+A,B");
    assert_eq!(record.is_broken(&hash, at(HOUR)), Some("too slow"));
    assert_eq!(record.is_broken(&hash, at(2 * HOUR)), None);
    record.made(&hash, &bases[0].plugins, &keys(&["a"]));
    assert_eq!(record.is_broken(&hash, at(HOUR)), None);
    // A record survives its file, and somebody may want all of it tried again.
    record.failed(
        &now,
        &keys(&["a"]),
        None,
        &[],
        "no",
        Fault::Unfit,
        false,
        None,
        at(HOUR),
    );
    let text = serde_json::to_string(&record).unwrap();
    assert_eq!(serde_json::from_str::<Record>(&text).unwrap(), record);
    assert!(!record.trouble.is_empty());
    record.forget_trouble();
    assert_eq!(how(&now, &record, &bases, 1), "base0+A");
    assert_eq!(record.builds, 1, "that is no trouble");
}

/// A test server and the real one, or two branches: what the other's builds had is no change of this one's.
#[test]
fn two_recipes_of_a_server_in_turn() {
    let j = Jars::default();
    let (test, real) = (["B 1", "Test 1"], ["B 1", "Real 1"]);
    let with = |mine: &str, others: [&str; 2]| j.plugins(&[mine, others[0], others[1]]);
    let mut record = Record::default();
    let build = |record: &mut Record, now: &Plugins, t| record.built(now, Some(&off(&[])), at(t));
    for _ in 0..3 {
        build(&mut record, &with("Mine 1", test), 0);
        build(&mut record, &with("Mine 1", real), 0);
    }
    // Mine alone has changed for either of them, and one base for each is all that they need.
    let both = [j.base("test", &test), j.base("real", &real)];
    for (n, others) in [(2, test), (3, real), (4, test), (5, real)] {
        let now = with(&format!("Mine {n}"), others);
        assert_eq!(
            choose(&now, &record, &[], at(0)).wanted,
            Some(keys(&["mine"])),
            "{n}"
        );
        let c = choose(&now, &record, &both, at(0));
        let id = if others == test { "test" } else { "real" };
        assert_eq!(said(&now, &c), (format!("{id}+Mine"), String::new()));
        build(&mut record, &now, 0);
    }

    // For how long the other one may not be built.
    let one = j.plugins(&["Mine 9", "B 1"]);
    let is_new = |r: &Record| r.changed(&with("Mine 9", real)).contains("real");
    let mut often = record.clone();
    for _ in 0..50 {
        build(&mut often, &one, 1);
    }
    assert!(!is_new(&often));
    build(&mut often, &one, 1);
    assert!(is_new(&often));
    build(&mut record, &one, 30 * DAY);
    assert!(!is_new(&record));
    build(&mut record, &one, 30 * DAY + 1);
    assert!(is_new(&record));
}

#[test]
fn another_runtime_has_another_chance() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let (server, old, new) = (Digest([1; 32]), Digest([2; 32]), Digest([3; 32]));
    let j = Jars::default();
    let r = remember(&store, &server, &old, |r| {
        r.built(&j.plugins(&["A 1"]), None, at(0));
        r.broken("base0", "no", false, at(0));
    });
    assert_eq!(remembered(&store, &server, &old), r.unwrap());
    let r = remembered(&store, &server, &new);
    assert_eq!((r.builds, r.is_broken("base0", at(1))), (1, None));
}

/// At a start such a one may come first, and finds nobody then.
#[test]
fn a_late_plugin_that_asks_for_one_that_is_there_is_said() {
    let j = Jars::default();
    let p = j.plugins(&[
        "Vault 1",
        "A 1 asks Vault,Gone",
        "B 1 after Vault asks Vault",
        "C 1 asks A",
        "D 1 after B asks Vault",
        "First 1 early asks Vault",
        "Lib 1 early",
        "E 1 asks Lib",
    ]);
    assert_eq!(p.undeclared(&keys(&["b", "c", "d"])).len(), 1);
    assert_eq!(
        p.undeclared(&keys(&["a", "b", "c", "d"])),
        ["A uses Vault, which its plugin.yml doesn't name: at a start A may come first"]
    );
    assert!(p.undeclared(&keys(&["a", "b", "c", "first", "vault"])).is_empty());
    // Whom somebody comes after that it names comes before it as well, and so do those before the worlds.
    assert!(p.undeclared(&keys(&["d", "e"])).is_empty());
    assert_eq!(p.undeclared(&keys(&["first"])).len(), 1);
}

#[test]
fn a_wanted_base_is_outdated_by_another_version_of_what_it_has() {
    let j = Jars::default();
    let base = j.plugins(&["B 1", "x.txt 1"]);
    for (newer, is_outdated) in [
        (&["A 3", "B 1", "x.txt 1"][..], false),
        (&["B 2", "x.txt 1"], true),
        (&["B 1", "x.txt 2"], true),
        // Another recipe of the server.
        (&["C 1"], false),
    ] {
        assert_eq!(base.is_outdated_by(&j.plugins(newer)), is_outdated, "{newer:?}");
    }
}

/// The word of each reason is the API's, and what it means is in the docs, which whoever sees one looks up.
#[test]
fn every_reason_is_explained() {
    let docs = include_str!("../../../../docs/recipe.md");
    for r in Reason::ALL {
        let row = format!("| `{}` |", r.as_str());
        assert_eq!(docs.matches(&row).count(), 1, "{row}");
    }
    let said = |r: &str, detail: Option<&str>, used| Layering {
        used,
        reason: Some(r.into()),
        detail: detail.map(str::to_owned),
        ..Layering::default()
    };
    let l = Whole::new(Reason::NoRoom, "the disk is nearly full").layering();
    assert_eq!(worth_saying(&l), Some("the disk is nearly full"));
    assert!(!l.lacked_memory);
    assert_eq!(worth_saying(&said("first_build", Some("x"), false)), None);
    assert_eq!(worth_saying(&said("disabled", None, false)), None);
    // A later version's.
    assert_eq!(worth_saying(&said("tired", None, false)), Some("tired"));
    assert_eq!(worth_saying(&said("no_room", None, true)), None);
    assert_eq!(worth_saying(&Layering::default()), None);
}

#[test]
fn whoever_changed_is_to_blame_and_belongs_in_the_next_base() {
    let j = Jars::default();
    let none = keys(&[]);
    let blamed = |r: &Record| r.trouble.keys().cloned().collect::<Vec<_>>();
    // A changes all the time. S comes, and fails.
    let mut record = j.after(&[&["A 1", "B 1"], &["A 2", "B 1"]]);
    let mut bases = vec![j.base("base0", &["B 1"])];
    let with_s = j.plugins(&["A 2", "B 1", "S 1"]);
    let choice = choose(&with_s, &record, &bases, at(0));
    assert_eq!(said(&with_s, &choice), ("base0+A,S".into(), String::new()));
    let late = choice.how.unwrap().late;
    // Somebody who isn't among them is no help.
    let fault = Fault::Failed;
    record.failed(
        &with_s,
        &late,
        Some("B"),
        &[],
        "too late",
        fault,
        false,
        Some(&none),
        at(0),
    );
    record.built(&with_s, Some(&off(&[])), at(0));
    assert_eq!(blamed(&record), ["late s"]);
    let again = choose(&with_s, &record, &bases, at(1));
    let why = "failed_before: S isn't loaded into a running server for now. The last time: too late";
    assert_eq!(said(&with_s, &again), (why.into(), "A".into()));
    bases.push(j.base("base1", &["B 1", "S 1"]));
    let next = j.plugins(&["A 3", "B 1", "S 1"]);
    let choice = choose(&next, &record, &bases, at(1));
    assert_eq!(said(&next, &choice), ("base1+A".into(), String::new()));

    // Nothing had changed: it may have been any of them.
    record.built(&next, Some(&off(&[])), at(0));
    let late = choice.how.unwrap().late;
    record.failed(&next, &late, None, &[], "no", fault, false, Some(&none), at(1));
    assert_eq!(blamed(&record), ["late a", "late s"]);
    // Two came, and the server says which one it was.
    let two = j.plugins(&["A 3", "B 1", "S 1", "T 1", "U 1"]);
    let mut record = j.after(&[&["A 3", "B 1", "S 1"]]);
    record.failed(
        &two,
        &keys(&["t", "u"]),
        Some("U"),
        &[],
        "no",
        fault,
        false,
        Some(&none),
        at(1),
    );
    assert_eq!(blamed(&record), ["late u"]);
}

#[test]
fn some_recipes_are_never_layered() {
    let j = Jars::default();
    for (more, files, reason) in [
        ("", &[][..], ""),
        ("[snapshot]\nbake = true", &[], "needs_bake"),
        ("[snapshot]\nready = \"log:Done\"", &[], "ready_log"),
        ("[java]\nargs = [\"-Dx=plugins/x\"]", &[], "java_args"),
        ("", &["help.yml 1"], "server_files"),
        ("", &["permissions.yml 1"], "server_files"),
        ("", &["bukkit.yml 1"], ""),
    ] {
        let r = refusal(&j.recipe(more, files));
        assert_eq!(r.map_or("", |w| w.reason.as_str()), reason, "{more} {files:?}");
    }
    let mut folia = j.recipe("", &[]);
    folia.server.kind = crate::recipe::ServerType::Folia;
    let why = refusal(&folia).unwrap();
    assert_eq!(
        (why.reason, &*why.detail),
        (Reason::ServerType, "a running Folia server takes no plugins")
    );

    for (lines, reason) in [
        (&["Odd 1"][..], "unclear_plugin"),
        (&["A 1", "a 1"], "unclear_plugin"),
        (&["update/A.jar 1"], "update_folder"),
    ] {
        let why = Plugins::of(&j.recipe("", lines), &j).unwrap_err();
        assert_eq!(why.reason.as_str(), reason, "{}", why.detail);
    }
    // Where a jar goes may rule it out as well; and the recipe may say that a bake isn't needed.
    let mut r = j.recipe("", &["A 1"]);
    r.artifacts.iter_mut().find(|a| a.is_plugin_jar()).unwrap().dest = "plugins/A.JAR".into();
    let p = Plugins::of(&r, &j).unwrap();
    assert!(p.stays("a").unwrap().detail.contains("has to end in .jar"));
    for more in ["[snapshot]\nbake = false", "[network]\negress = \"nat\""] {
        let p = Plugins::of(&j.recipe(more, &["A 1 afar"]), &j).unwrap();
        assert_eq!(p.stays("a"), None);
    }
}

#[test]
fn a_base_is_the_server_without_the_late_plugins() {
    let j = Jars::default();
    let lines = ["A 1", "A/config.yml 1", "B 1"];
    let with = |lines: &[&str], more: &str| j.recipe(&format!("[snapshot]\n{more}"), lines);
    let r = with(&lines, "");
    let late = Plugins::of(&r, &j).unwrap().files(&BTreeSet::from(["a".into()]));
    assert_eq!(
        late.keys().collect::<Vec<_>>(),
        ["plugins/A.jar", "plugins/A/config.yml"]
    );
    let base = base_recipe(&r, &late);
    assert_eq!(base.recipe_hash(), with(&["B 1"], "").recipe_hash());

    // Before the warmup lines a server does nothing that they may be there to change.
    let warm = with(&lines, "warmup = [{ line = \"gamerule doMobSpawning false\" }]");
    assert_eq!((is_taken_at_ready(&r), is_taken_at_ready(&warm)), (false, true));
    let at_ready = base_recipe(&warm, &late);
    let nothing = with(&["B 1"], "warmup_join = false\nsettle = \"0s\"");
    assert_eq!(at_ready.recipe_hash(), nothing.recipe_hash());

    // What is remembered of the server is the same.
    assert_eq!(server_key(&warm), server_key(&r));
    assert_eq!(server_key(&r), server_key(&base));
    assert_eq!(server_key(&r), server_key(&with(&[], "")));
    assert_ne!(server_key(&r), server_key(&with(&lines, "prep = false")));
    assert!(Plugins::of(&with(&[], ""), &j).unwrap().is_empty());
}

#[test]
fn which_bases_go_and_in_which_order() {
    // What it is of (0: no build can use it), and the days since it was made and used.
    let base = |(i, &(of, made, used)): (usize, &(u8, i64, i64))| Kept {
        id: i.to_string(),
        of: (of > 0).then_some(Digest([of; 32])),
        made: at(100 * DAY - made * DAY),
        used: at(100 * DAY - used * DAY),
    };
    let gone = |bases: &[(u8, i64, i64)], short| {
        let gone = surplus_of(bases.iter().enumerate().map(base).collect(), at(100 * DAY), short);
        let word = |why: &str| why.split(' ').next_back().unwrap().to_owned();
        gone.iter()
            .map(|(id, why)| format!("{id} {}", word(why)))
            .collect::<Vec<_>>()
    };
    let none: [&str; 0] = [];
    assert_eq!(gone(&[], false), none);
    assert_eq!(gone(&[(1, 9, 1), (2, 1, 1)], false), none);
    // The newer one of the same stays, though the other was used since it was made.
    assert_eq!(gone(&[(1, 3, 1), (1, 2, 2)], false), ["0 one"]);
    // Beyond two, by their last use.
    assert_eq!(
        gone(&[(1, 9, 1), (2, 1, 1), (3, 2, 2), (4, 9, 0)], false),
        ["2 since", "0 since"]
    );
    assert_eq!(
        gone(&[(0, 0, 0), (1, 9, 4), (2, 9, 3)], false),
        ["0 it", "1 days"]
    );
    // All of them, if there is no room: those kept for nothing first, then the longest unused.
    assert_eq!(
        gone(&[(1, 9, 0), (2, 9, 4), (3, 5, 1)], true),
        ["1 days", "2 room", "0 room"]
    );
}

/// A base of the same server that has or lacks others is another recipe's.
#[test]
fn a_base_takes_the_place_of_the_one_with_the_same_plugins() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let base = |id: &str, made: i64, with: &[&str], at_ready| {
        let of = BaseOf {
            with: with.iter().map(|n| (*n).to_owned()).collect(),
            at_ready,
            ..a_base(&["A"])
        };
        let mut m = crate::manifest::tests::sample();
        m.id = id.into();
        m.created_at = at(made);
        m.extra = of.mark();
        assert_eq!((BaseOf::read(&m), is_base(&m)), (Some(of), true));
        m
    };
    let bases = [
        base("old", 1, &["B", "T"], false),
        base("new", 2, &["B", "T"], false),
        base("other", 1, &["B", "R"], false),
        base("at ready", 1, &["B", "T"], true),
    ];
    let gone = |usable: &dyn Fn(&Manifest) -> bool| surplus(&store, &bases[..3], usable, at(3), false);
    assert_eq!(gone(&|_| true), [("old".to_owned(), "there is a newer one")]);
    let gone = gone(&|m| m.id != "new");
    assert_eq!(gone, [("new".to_owned(), "no build can use it")]);
    let two = [bases[1].clone(), bases[3].clone()];
    assert!(surplus(&store, &two, &|_| true, at(3), false).is_empty());
    let mut mine = bases[0].clone();
    BaseOf::unmark(&mut mine);
    assert_eq!((BaseOf::read(&mine), is_base(&mine)), (None, false));
    assert!(
        surplus(
            &store,
            &[crate::manifest::tests::sample()],
            &|_| true,
            at(3),
            true
        )
        .is_empty()
    );
}
