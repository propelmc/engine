use super::*;
use crate::recipe::Recipe;
use crate::resolved::{Resolution, ResolvedFile};
use std::cell::RefCell;

/// Plugins as a line each: `A 1`, or `A 2 after B,C before D provides E libraries start afar 200M`; or a
/// file, `A/config.yml 1`. The number is the version.
#[derive(Default)]
struct Jars(RefCell<BTreeMap<Sha256Hex, (PluginInfo, bool, u64)>>);

impl super::Jars for Jars {
    fn info(&self, jar: &Sha256Hex) -> Result<PluginInfo, String> {
        let known = self.0.borrow().get(jar).map(|j| j.0.clone());
        known.filter(|i| i.name != "Odd").ok_or("no such jar".into())
    }
    fn bytes(&self, file: &Sha256Hex) -> u64 {
        self.0.borrow().get(file).map_or(1, |j| j.2)
    }
    fn is_from_afar(&self, jar: &Sha256Hex) -> bool {
        self.0.borrow()[jar].1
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
            let mut info = PluginInfo {
                name: name.into(),
                ..PluginInfo::default()
            };
            let (mut afar, mut bytes) = (false, 1);
            words.next();
            while let Some(w) = words.next() {
                let mut names = || words.next().unwrap().split(',').map(plugin_key).collect();
                match w {
                    "after" => info.after = names(),
                    "before" => info.before = names(),
                    "provides" => info.provides = names(),
                    "libraries" => info.has_libraries = true,
                    "start" => info.needs_start = Some("it says so".into()),
                    "afar" => afar = true,
                    size => bytes = size.strip_suffix('M').unwrap().parse::<u64>().unwrap() << 20,
                }
            }
            self.0.borrow_mut().insert(sha256, (info, afar, bytes));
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
        }
    }

    /// What is remembered after one build with each of these plugins.
    fn after(&self, builds: &[&[&str]]) -> Record {
        let mut r = Record::default();
        for b in builds {
            r.built(&self.plugins(b));
        }
        r
    }
}

fn at(s: i64) -> Timestamp {
    Timestamp::from_second(s).unwrap()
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
        (&[&["A 1"]], &[], &["A 1"], "no_base: no base has", ""),
        // The second is whole and wants a base, the third has one.
        (
            &[&["A 1", "B 1"]],
            &[],
            &["A 2", "B 1"],
            "no_base: there is no base without A yet",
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
            "no_base: there is no base without A",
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
        // The base that leaves the fewest to load; a better one where one is loaded for nothing.
        (
            &[&["A 1", "B 1"]],
            &[&[], &["B 1"], &["A 1"]],
            &["A 2", "B 1"],
            "base1+A",
            "",
        ),
        (&changed_once, &[&[]], &["A 2", "B 1"], "base0+A,B", "A"),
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

#[test]
fn a_refusal_lasts_and_a_failure_is_for_an_hour() {
    let j = Jars::default();
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let bases = [j.base("base0", &["B 1"]), j.base("base1", &[])];
    let now = j.plugins(&["A 2", "B 1"]);
    let how = |now: &Plugins, r: &Record, t| said(now, &choose(now, r, &bases, at(t))).0;
    assert_eq!(how(&now, &record, 0), "base0+A");

    record.failed(&now, &keys(&["a"]), None, "no network", Fault::Failed, at(0));
    assert_eq!(
        how(&now, &record, 3599),
        "failed_before: A didn't load into a running server before: no network"
    );
    assert_eq!(how(&now, &record, 3600), "base0+A");
    // Another version is another matter.
    let next = j.plugins(&["A 3", "B 1"]);
    assert_eq!(how(&next, &record, 1), "base0+A");

    record.failed(&now, &keys(&["a"]), None, "not this one", Fault::Refused, at(0));
    assert!(how(&now, &record, 29 * 86_400).contains("not this one"));
    // It may be about any plugin of the recipe: A needs one that isn't there, or its command is B's.
    for changed in [&["A 2", "B 2"][..], &["A 2", "B 1", "C 1"]] {
        let bases = [j.base("base2", &changed[1..])];
        let now = j.plugins(changed);
        let (how, _) = said(&now, &choose(&now, &record, &bases, at(3601)));
        assert_eq!(how, "base2+A");
    }

    // A base that can't be restored is left alone for a while.
    record.broken("base0", "gone".into(), at(0));
    assert_eq!(how(&next, &record, 1), "base1+A,B");
    assert_eq!(how(&next, &record, 3600), "base0+A");
    // Nor is another made at once of the recipe that one couldn't be made of.
    record.broken(&bases[0].recipe_hash.to_string(), "too slow".into(), at(4000));
    assert_eq!(how(&next, &record, 4001), "base1+A,B");
    let hash = bases[0].recipe_hash.to_string();
    assert_eq!(record.is_broken(&hash, at(4001)), Some("too slow"));
    assert_eq!(record.is_broken(&hash, at(7600)), None);
    // What is over is forgotten, and a record survives its file.
    record.broken("base1", "gone".into(), at(7600));
    assert_eq!(record.unfit.len(), 2);
    let text = serde_json::to_string(&record).unwrap();
    assert_eq!(serde_json::from_str::<Record>(&text).unwrap(), record);
}

#[test]
fn what_a_plugin_does_too_late_is_every_versions_doing() {
    let j = Jars::default();
    let mut record = j.after(&[&["A 1", "B 1"]]);
    let bases = [j.base("base0", &["B 1"])];
    let now = j.plugins(&["A 2", "B 1"]);
    record.failed(
        &now,
        &keys(&["a"]),
        Some("A"),
        "it makes land",
        Fault::Unlike,
        at(0),
    );
    let next = j.plugins(&["A 3", "B 1"]);
    let how = |t| said(&next, &choose(&next, &record, &bases, at(t))).0;
    let why = "failed_before: A didn't load into a running server before: it makes land";
    assert_eq!(how(3599), why);
    assert_eq!(how(3600), "base0+A");
}

/// Its `plugin.yml` doesn't say so, but Shop turns itself off where there is no Vault.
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
    record.off(&off, &keys(&["vault"]));
    let next = choose(&now, &record, &[], at(0));
    assert_eq!(next.wanted, Some(keys(&["shop", "vault"])));
    // Not even one that is there is used as it was.
    let bases = [j.base("old", &["Shop 1", "B 1"]), j.base("new", &["B 1"])];
    assert_eq!(
        said(&now, &choose(&now, &record, &bases[..1], at(0)))
            .0
            .split(':')
            .next(),
        Some("no_base")
    );
    assert_eq!(
        said(&now, &choose(&now, &record, &bases, at(0))).0,
        "new+Shop,Vault"
    );

    record.built(&now);
    assert_eq!(record.needs.len(), 1);
    record.built(&j.plugins(&["Vault 2", "B 1"]));
    assert!(record.needs.is_empty(), "it is gone from the recipe");
}

#[test]
fn another_runtime_has_another_chance() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let (server, old, new) = (Digest([1; 32]), Digest([2; 32]), Digest([3; 32]));
    let j = Jars::default();
    let r = remember(&store, &server, &old, |r| {
        r.built(&j.plugins(&["A 1"]));
        r.broken("base0", "no".into(), at(0));
        r.off(&keys(&["shop"]), &keys(&["a"]));
    });
    assert_eq!(remembered(&store, &server, &old), r.unwrap());
    let r = remembered(&store, &server, &new);
    assert_eq!(
        (r.builds, r.is_broken("base0", at(1)), r.needs.len()),
        (1, None, 0)
    );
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
    // A changes all the time. S comes, and fails.
    let mut record = j.after(&[&["A 1", "B 1"], &["A 2", "B 1"]]);
    let mut bases = vec![j.base("base0", &["B 1"])];
    let with_s = j.plugins(&["A 2", "B 1", "S 1"]);
    let choice = choose(&with_s, &record, &bases, at(0));
    assert_eq!(said(&with_s, &choice), ("base0+A,S".into(), String::new()));
    let late = choice.how.unwrap().late;
    // Somebody who isn't among them is no help.
    record.failed(&with_s, &late, Some("B"), "too late", Fault::Failed, at(0));
    record.built(&with_s);
    assert_eq!(record.unfit.len(), 1);
    let again = choose(&with_s, &record, &bases, at(1));
    let why = "failed_before: S didn't load into a running server before: too late";
    assert_eq!(said(&with_s, &again), (why.into(), "A".into()));
    bases.push(j.base("base1", &["B 1", "S 1"]));
    let next = j.plugins(&["A 3", "B 1", "S 1"]);
    let choice = choose(&next, &record, &bases, at(1));
    assert_eq!(said(&next, &choice), ("base1+A".into(), String::new()));

    // Nothing had changed: it may have been any of them.
    record.built(&next);
    let late = choice.how.unwrap().late;
    record.failed(&next, &late, None, "no", Fault::Failed, at(1));
    assert_eq!(record.unfit.len(), 2);
    // Two came, and the server says which one it was.
    let two = j.plugins(&["A 3", "B 1", "S 1", "T 1", "U 1"]);
    let mut record = j.after(&[&["A 3", "B 1", "S 1"]]);
    record.failed(&two, &keys(&["t", "u"]), Some("U"), "no", Fault::Failed, at(1));
    assert_eq!(
        record.unfit.keys().collect::<Vec<_>>(),
        [&two.list["u"].digest().to_string()]
    );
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
fn a_base_is_the_server_without_the_late_plugins_and_the_warmup_lines() {
    let j = Jars::default();
    let lines = ["A 1", "A/config.yml 1", "B 1"];
    let with = |lines: &[&str], more: &str| j.recipe(&format!("[snapshot]\n{more}"), lines);
    let r = with(&lines, "warmup = [{ line = \"a go\" }]");
    let late = Plugins::of(&r, &j).unwrap().files(&BTreeSet::from(["a".into()]));
    assert_eq!(
        late.keys().collect::<Vec<_>>(),
        ["plugins/A.jar", "plugins/A/config.yml"]
    );
    let base = base_recipe(&r, &late);
    assert_eq!(base.recipe_hash(), with(&["B 1"], "").recipe_hash());

    assert_eq!(server_key(&r), server_key(&base));
    assert_eq!(server_key(&r), server_key(&with(&[], "")));
    assert_ne!(server_key(&r), server_key(&with(&lines, "prep = false")));
    assert!(Plugins::of(&with(&[], ""), &j).unwrap().is_empty());
}

#[test]
fn the_bases_that_are_kept_for_nothing() {
    let day = 86_400;
    // Its server (0: no build can use it), and the days since it was made and used.
    let base = |(i, &(server, made, used)): (usize, &(u8, i64, i64))| Kept {
        id: i.to_string(),
        server: (server > 0).then_some(Digest([server; 32])),
        made: at(100 * day - made * day),
        used: at(100 * day - used * day),
    };
    let gone = |bases: &[(u8, i64, i64)], short| {
        let gone = surplus_of(bases.iter().enumerate().map(base).collect(), at(100 * day), short);
        let word = |why: &str| why.split(' ').next_back().unwrap().to_owned();
        gone.iter()
            .map(|(id, why)| format!("{id} {}", word(why)))
            .collect::<Vec<_>>()
    };
    let none: [&str; 0] = [];
    assert_eq!(gone(&[], false), none);
    assert_eq!(gone(&[(1, 9, 1), (2, 1, 1)], false), none);
    // The newer one of a server stays, though the other was used since it was made.
    assert_eq!(gone(&[(1, 3, 1), (1, 2, 2)], false), ["0 one"]);
    // Beyond two, by their last use, then by when they were made.
    assert_eq!(
        gone(&[(1, 9, 1), (2, 1, 1), (3, 2, 2), (4, 9, 0)], false),
        ["0 since", "2 since"]
    );
    assert_eq!(
        gone(&[(0, 0, 0), (1, 9, 4), (2, 9, 3)], false),
        ["0 it", "1 days"]
    );
    assert_eq!(gone(&[(1, 9, 1), (2, 9, 4)], true), ["0 full", "1 days"]);
}
