//! Which other plugins a plugin's code asks for, whatever its `plugin.yml` says of them: whom it looks for by
//! name, and whose classes it uses, also by a name of theirs in a string, as `Class.forName` takes it. A
//! server doesn't mind either, so nobody may have noticed.
//!
//! This reads the constants of its classes, not their code. So it is a guess: a class that calls
//! `getPlugin("Vault")` for a command only, when all plugins run, counts as well. A plugin's name counts only
//! in a class that looks for one itself, as it may be any word: not the one in `new Hook("Vault")`, whose
//! base class looks. Nor does this see a name put together as it runs, or into jars within the jar.
//!
//! The jar is anybody's, and the daemon reads it: what is kept of it has a limit ([`MAX_WORDS`]), and whoever
//! waits for it may stop it. Of a jar that is too much there is what was found until then, and of one with
//! something in it that is no class, all else.

use super::{Jar, PluginInfo, plugin_key};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Which [`Uses`] this finds in a jar: another one, whenever that changes.
pub const VERSION: u32 = 2;

/// What a plugin's code asks for, and what there is of it for others.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uses {
    /// The words in the classes that look for a plugin by its name, as [`plugin_key`]s.
    names: BTreeSet<String>,
    /// The packages of the classes that its own use or have the names of, and the jar doesn't have.
    packages: BTreeSet<String>,
    /// Those of its own classes.
    own: BTreeSet<String>,
}

impl Uses {
    #[cfg(test)]
    pub fn known(names: Vec<String>, own: Vec<String>) -> Uses {
        Uses {
            names: names.into_iter().collect(),
            own: own.into_iter().collect(),
            ..Uses::default()
        }
    }

    /// Whether it asks for the plugin `other`, whose own code is `theirs`.
    pub fn asks_for(&self, other: &PluginInfo, theirs: &Uses) -> bool {
        let is_named = |name: &String| self.names.contains(name);
        // Its jar may have others' classes in it, but these have names of their own.
        let is_theirs = |p: &String| {
            is_within(p, home(&other.package)) || (theirs.own.contains(p) && is_akin(p, &other.package))
        };
        is_named(&plugin_key(&other.name))
            || other.provides.iter().any(is_named)
            || self.packages.iter().any(is_theirs)
    }

    /// Whether the jar has the package of the class called `name`.
    pub fn has_class(&self, name: &str) -> bool {
        name.rsplit_once('.')
            .is_some_and(|(package, _)| self.own.contains(package))
    }

    fn len(&self) -> usize {
        self.names.len() + self.packages.len() + self.own.len()
    }
}

/// Whether two packages are of the same people, by the first two words of their names.
fn is_akin(a: &str, b: &str) -> bool {
    let people = |p: &str| p.splitn(3, '.').take(2).map(str::to_owned).collect::<Vec<_>>();
    let a = people(a);
    a.len() == 2 && a == people(b)
}

/// Where a plugin keeps its classes, by the package of its main class: many have a part for each kind of
/// server, and what others use is beside it.
fn home(package: &str) -> &str {
    match package.rsplit_once('.') {
        Some((home, "bukkit" | "spigot" | "paper")) if home.contains('.') => home,
        _ => package,
    }
}

/// Whether `package` is `home`, or in it. A `home` of one word may be anybody's.
fn is_within(package: &str, home: &str) -> bool {
    match package.strip_prefix(home) {
        Some("") => !home.is_empty(),
        Some(rest) => home.contains('.') && rest.starts_with('.'),
        None => false,
    }
}

/// The largest class that is read, and what all of a jar's may come to.
const MAX_CLASS: u64 = 16 << 20;
const MAX_CLASSES: u64 = 1 << 30;
/// The most words that are kept of a jar, and the longest package. The largest plugins have a few thousand.
const MAX_WORDS: usize = 50_000;
const MAX_PACKAGE: usize = 255;

/// What was found in a jar.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub uses: Uses,
    /// What of it was passed over first, and why.
    pub missed: Option<String>,
}

/// What the plugin in the jar at `path` asks for. `Err`: the file can't be read now, or `is_stopped` said so.
pub fn uses(path: &Path, is_stopped: &dyn Fn() -> bool) -> Result<Scan, String> {
    let failed = RefCell::new(None);
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut found = Scan::default();
    let scanned = Jar::open(OnDisk {
        file,
        failed: &failed,
    })
    .and_then(|jar| {
        scan(jar, &mut found, &|| match &*failed.borrow() {
            Some(why) => Err(why.clone()),
            None if is_stopped() => Err("it was stopped".to_owned()),
            None => Ok(()),
        })
    });
    match (failed.into_inner(), scanned) {
        (Some(why), _) => Err(why),
        (None, Err(why)) if is_stopped() => Err(why),
        (None, scanned) => Ok(Scan {
            missed: scanned.err(),
            ..found
        }),
    }
}

/// A file that notes why the disk failed, which is no fault of what is in the file.
struct OnDisk<'a> {
    file: std::fs::File,
    failed: &'a RefCell<Option<String>>,
}

impl OnDisk<'_> {
    fn note<T>(&self, done: std::io::Result<T>) -> std::io::Result<T> {
        done.inspect_err(|e| drop(self.failed.borrow_mut().replace(e.to_string())))
    }
}

impl Read for OnDisk<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.file.read(buf);
        self.note(read)
    }
}

impl Seek for OnDisk<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let at = self.file.seek(to);
        self.note(at)
    }
}

/// Adds what `jar` has to `found`, for as long as `goes_on` before each class. `Err`: there is more.
fn scan<R: Read + Seek>(
    mut jar: Jar<R>,
    found: &mut Scan,
    goes_on: &dyn Fn() -> Result<(), String>,
) -> Result<(), String> {
    let own: HashSet<String> = jar.names().filter_map(class_of).map(str::to_owned).collect();
    let Scan { uses, missed } = found;
    let packages = own.iter().filter_map(|class| package_of(class));
    uses.own.extend(packages.take(MAX_WORDS));
    let mut read = 0;
    let is_class = |name: &str| class_of(name).is_some();
    jar.read_each(is_class, MAX_CLASS, |name, body| {
        goes_on()?;
        // Some obfuscators leave entries that no server ever reads.
        let class = body.and_then(|body| {
            read += body.len() as u64;
            Constants::of(body).ok_or_else(|| format!("{name} isn't a class"))
        });
        let constants = match class {
            Ok(constants) => constants,
            Err(why) => {
                missed.get_or_insert(why);
                return Ok(());
            }
        };
        let others = constants.classes().filter(|c| !own.contains(*c));
        uses.packages.extend(others.filter_map(package_of));
        let named = constants.strings().filter(|s| is_class_name(s));
        let named = named.map(|s| s.replace('.', "/")).filter(|c| !own.contains(c));
        uses.packages.extend(named.filter_map(|c| package_of(&c)));
        if constants.looks_for_plugins() {
            let names = constants.strings().filter(|s| is_name(s));
            uses.names.extend(names.map(plugin_key));
        }
        if read > MAX_CLASSES || uses.len() > MAX_WORDS {
            return Err("its classes are too much to read".into());
        }
        Ok(())
    })
}

/// The package of `class`, an internal name, if it is in one.
fn package_of(class: &str) -> Option<String> {
    let (package, _) = class.rsplit_once('/')?;
    (package.len() <= MAX_PACKAGE).then(|| package.replace('/', "."))
}

/// The class that a jar has under `entry`, by its internal name (`a/b/C`).
fn class_of(entry: &str) -> Option<&str> {
    let name = entry.strip_suffix(".class")?;
    // One for newer Java versions.
    let of_a_version = |v: &'_ str| v.split_once('/').map(|(_, class)| class.len());
    match name
        .strip_prefix("META-INF/versions/")
        .map(|v| (v, of_a_version(v)))
    {
        Some((v, Some(len))) => Some(&v[v.len() - len..]),
        _ => Some(name),
    }
}

/// Whether `s` looks like the name of a class in a package, as code has it: `a.b.C`.
fn is_class_name(s: &str) -> bool {
    let is_word = |w: &str| {
        !w.starts_with(|c: char| c.is_ascii_digit())
            && !w.is_empty()
            && w.chars().all(|c| c.is_ascii_alphanumeric() || "_$".contains(c))
    };
    s.rsplit_once('.')
        .is_some_and(|(_, class)| class.starts_with(|c: char| c.is_ascii_uppercase()))
        && s.split('.').all(is_word)
}

/// Whether a plugin may be called so.
fn is_name(s: &str) -> bool {
    let is_usual = |c: char| c.is_ascii_alphanumeric() || "_.- ".contains(c);
    (1..=64).contains(&s.len()) && s.chars().all(is_usual)
}

/// A class file's constant pool, as far as this needs it. Each has its own number, from 1 on.
struct Constants<'a>(Vec<Constant<'a>>);

#[derive(Clone, Copy)]
enum Constant<'a> {
    Text(&'a str),
    /// Of the text with this number.
    Class(u16),
    String(u16),
    /// The number of its [`Constant::NameAndType`].
    Method(u16),
    /// The numbers of the two texts.
    NameAndType(u16, u16),
    Other,
}

impl<'a> Constants<'a> {
    /// `None`: `class` isn't one.
    fn of(class: &'a [u8]) -> Option<Constants<'a>> {
        let mut rest = class;
        let mut take = |n: usize| {
            let (taken, after) = rest.split_at_checked(n)?;
            rest = after;
            Some(taken)
        };
        let number = |b: &[u8], at: usize| u16::from_be_bytes([b[at], b[at + 1]]);
        let head = take(10)?;
        if head[..4] != [0xca, 0xfe, 0xba, 0xbe] {
            return None;
        }
        let count = usize::from(number(head, 8));
        let mut all = vec![Constant::Other];
        while all.len() < count {
            let constant = match take(1)?[0] {
                1 => {
                    let len = usize::from(number(take(2)?, 0));
                    // Not quite UTF-8 where it isn't ASCII: no name of a class or plugin that matters here.
                    std::str::from_utf8(take(len)?).map_or(Constant::Other, Constant::Text)
                }
                7 => Constant::Class(number(take(2)?, 0)),
                8 => Constant::String(number(take(2)?, 0)),
                10 | 11 => Constant::Method(number(take(4)?, 2)),
                12 => {
                    let both = take(4)?;
                    Constant::NameAndType(number(both, 0), number(both, 2))
                }
                // A long or a double has two numbers.
                5 | 6 => {
                    take(8)?;
                    all.push(Constant::Other);
                    Constant::Other
                }
                tag => {
                    take(match tag {
                        16 | 19 | 20 => 2,
                        15 => 3,
                        3 | 4 | 9 | 17 | 18 => 4,
                        _ => return None,
                    })?;
                    Constant::Other
                }
            };
            all.push(constant);
        }
        Some(Constants(all))
    }

    fn text(&self, number: u16) -> &'a str {
        match self.0.get(usize::from(number)) {
            Some(Constant::Text(s)) => s,
            _ => "",
        }
    }

    /// The classes that it names, itself too.
    fn classes(&self) -> impl Iterator<Item = &'a str> {
        self.0.iter().filter_map(|c| match c {
            // An array's is its elements' type: `[[La/b/C;`.
            Constant::Class(n) => Some(match self.text(*n).trim_start_matches('[') {
                array if array.ends_with(';') => array.strip_prefix('L')?.strip_suffix(';')?,
                plain => plain,
            }),
            _ => None,
        })
    }

    fn strings(&self) -> impl Iterator<Item = &'a str> {
        self.0.iter().filter_map(|c| match c {
            Constant::String(n) => Some(self.text(*n)),
            _ => None,
        })
    }

    /// Whether it calls what finds a plugin by its name.
    fn looks_for_plugins(&self) -> bool {
        let is_by_name = |c: &Constant<'_>| {
            let Constant::Method(both) = c else { return false };
            let Some(Constant::NameAndType(name, takes)) = self.0.get(usize::from(*both)) else {
                return false;
            };
            matches!(self.text(*name), "getPlugin" | "isPluginEnabled")
                && self.text(*takes).starts_with("(Ljava/lang/String;)")
        };
        self.0.iter().any(is_by_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jar::tests::zip;
    use std::io::Cursor;

    /// A class file's constants: the classes it uses, the strings it has, and the methods it calls.
    fn class(classes: &[&str], strings: &[&str], methods: &[(&str, &str)]) -> Vec<u8> {
        let mut pool: Vec<u8> = Vec::new();
        let mut count = 1u16;
        let mut add = |tag: u8, body: &[u8], numbers: u16| {
            pool.push(tag);
            pool.extend(body);
            count += numbers;
            count - numbers
        };
        let text = |s: &str| [&(s.len() as u16).to_be_bytes(), s.as_bytes()].concat();
        let two = |a: u16, b: u16| [a.to_be_bytes(), b.to_be_bytes()].concat();
        add(5, &7u64.to_be_bytes(), 2);
        add(3, &7u32.to_be_bytes(), 1);
        for (tag, words) in [(7, classes), (8, strings)] {
            for word in words {
                let n = add(1, &text(word), 1);
                add(tag, &n.to_be_bytes(), 1);
            }
        }
        for (name, takes) in methods {
            let (name, takes) = (add(1, &text(name), 1), add(1, &text(takes), 1));
            let both = add(12, &two(name, takes), 1);
            add(11, &two(1, both), 1);
        }
        add(15, &[6, 0, 1], 1);
        add(18, &two(0, 1), 1);
        add(1, &[0, 2, 0xc0, 0x80], 1);
        [
            &[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 65][..],
            &count.to_be_bytes(),
            &pool,
            b"and its code",
        ]
        .concat()
    }

    fn plugin(name: &str, main: &str, provides: &[&str]) -> PluginInfo {
        PluginInfo {
            name: name.into(),
            package: main.rsplit_once('.').map_or("", |(p, _)| p).into(),
            provides: provides.iter().map(|p| plugin_key(p)).collect(),
            ..PluginInfo::default()
        }
    }

    fn scan_all(jar: Vec<u8>) -> (Scan, Result<(), String>) {
        let mut found = Scan::default();
        let r = scan(Jar::open(Cursor::new(jar)).unwrap(), &mut found, &|| Ok(()));
        (found, r)
    }

    const BY_NAME: (&str, &str) = ("getPlugin", "(Ljava/lang/String;)Lorg/bukkit/plugin/Plugin;");

    #[test]
    fn a_plugin_asks_for_whom_it_looks_and_whose_classes_it_uses() {
        let hook = class(
            &["me/mine/Hook", "me/mine/Mine", "org/bukkit/Bukkit"],
            &["Vault", "My Core", "hello, world", ""],
            &[BY_NAME],
        );
        let enabled = class(&[], &["Shop"], &[("isPluginEnabled", "(Ljava/lang/String;)Z")]);
        // It says the name without looking, or looks by a class.
        let talks = class(
            &[],
            &["Towny"],
            &[("getPlugin", "(Ljava/lang/Class;)V"), ("get", "()V")],
        );
        let shared = class(
            &[
                "[[Lme/clip/papi/Api;",
                "[I",
                "me/mine/Shaded",
                "me/sk/we/math/Vector",
                "NoPackage",
            ],
            &[
                "Essentials",
                "com.acme.core.api.CoreApi$Hook",
                "me.mine.Mine",
                "me.gone.Old",
                "Broken net.shop.Shop",
                "net.shop.shop",
                "net.9shop.Shop",
                "net..shop.Shop",
                "Shop",
            ],
            &[],
        );
        let jar = zip(&[
            ("me/mine/Hook.class", &hook, true),
            ("me/mine/Mine.class", &enabled, false),
            ("me/mine/Talks.class", &talks, true),
            ("META-INF/versions/21/me/mine/Shaded.class", &shared, true),
            ("plugin.yml", b"name: Mine", false),
        ]);
        let (scan, r) = scan_all(jar);
        assert_eq!((r, scan.missed), (Ok(()), None));
        let uses = scan.uses;
        for (other, asks) in [
            (plugin("Vault", "net.vault.Vault", &[]), true),
            (plugin("my_core", "core.Core", &[]), true),
            (plugin("NewShop", "x.y.Shop", &["Shop"]), true),
            (plugin("Papi", "me.clip.papi.Plugin", &[]), true),
            // Its other classes are beside those for this kind of server.
            (plugin("WE", "me.sk.we.bukkit.Plugin", &[]), true),
            (plugin("Clip", "me.clip.Plugin", &[]), true),
            (plugin("Cl", "me.cl.Plugin", &[]), false),
            // Only a string has it, for a class that may not be there.
            (plugin("AcmeCore", "com.acme.core.Main", &[]), true),
            (plugin("Shops", "net.shop.Main", &[]), false),
            (plugin("Towny", "a.b.Towny", &[]), false),
            (plugin("Essentials", "a.b.Ess", &[]), false),
            // One word is too little to go by, and none is nothing.
            (plugin("Me", "me.Plugin", &[]), false),
            (plugin("Bare", "Plugin", &[]), false),
        ] {
            let theirs = Uses::default();
            assert_eq!(uses.asks_for(&other, &theirs), asks, "{}: {uses:?}", other.name);
        }
        // What others use needn't be beside the main class. But not all in a jar is its plugin's.
        let core = plugin("Core", "me.clip.core.plugin.Core", &[]);
        for (own, asks) in [
            (&["me.clip.papi", "me.clip.core.plugin"][..], true),
            (&["me.clip.core.plugin"], false),
        ] {
            let theirs = Uses {
                own: own.iter().map(|p| (*p).to_owned()).collect(),
                ..Uses::default()
            };
            assert_eq!(uses.asks_for(&core, &theirs), asks, "{own:?}");
            assert!(!uses.asks_for(&plugin("Shades", "org.other.Main", &[]), &theirs));
        }
        assert!(uses.own.contains("me.mine") && !uses.packages.contains("me.mine"));
        let text = serde_json::to_string(&uses).unwrap();
        assert_eq!(serde_json::from_str::<Uses>(&text).unwrap(), uses);
        assert!(is_within("me", "me"), "but the very package is it");
    }

    #[test]
    fn what_is_no_class_is_said() {
        let whole = class(&["a/B"], &[], &[BY_NAME]);
        let end = whole.len() - b"and its code".len();
        assert!(Constants::of(&whole[..end]).is_some());
        for (body, what) in [
            (&whole[..end - 1], "cut off"),
            (&whole[..9], "without a pool"),
            (&b"0123456789abcdef"[..], "something else"),
            (
                &[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 65, 0, 2, 99][..],
                "a tag of later",
            ),
        ] {
            let asks = class(&[], &["Vault"], &[BY_NAME]);
            let jar = zip(&[("a/B.class", body, false), ("a/C.class", &asks, true)]);
            let (scan, r) = scan_all(jar);
            let missed = scan.missed.as_deref();
            assert_eq!((r, missed), (Ok(()), Some("a/B.class isn't a class")), "{what}");
            let vault = plugin("Vault", "a.b.Vault", &[]);
            assert!(
                scan.uses.asks_for(&vault, &Uses::default()),
                "what comes after it counts"
            );
        }
    }

    #[test]
    fn a_jar_costs_no_more_than_so_much() {
        let many: Vec<String> = (0..60_000).map(|i| format!("p{i}/X")).collect();
        let classes: Vec<Vec<u8>> = many
            .chunks(20_000)
            .map(|some| class(&some.iter().map(String::as_str).collect::<Vec<_>>(), &[], &[]))
            .collect();
        let long = format!("{}/X", "x".repeat(MAX_PACKAGE + 1));
        let jar = zip(&[
            ("a/A.class", &class(&[&long], &[], &[]), true),
            ("a/B.class", &classes[0], true),
            ("a/C.class", &classes[1], true),
            ("a/D.class", &classes[2], true),
            ("a/E.class", &class(&["late/X"], &[], &[]), true),
        ]);
        let (scan, r) = scan_all(jar);
        assert!(r.unwrap_err().contains("too much"));
        // What was found until then stays: it is no less true.
        assert_eq!((scan.uses.packages.len(), scan.uses.own.len()), (60_000, 1));
        assert!(!scan.uses.packages.contains("late"));
    }

    #[test]
    fn a_disk_that_fails_and_a_cancel_say_nothing_of_a_jar() {
        let d = tempfile::tempdir().unwrap();
        let asks = class(&[], &["Vault"], &[BY_NAME]);
        let path = crate::jar::tests::write_jar(d.path(), "a.jar", &[("a/B.class", &asks, true)]);
        let found = uses(&path, &|| false).unwrap();
        assert!(found.missed.is_none() && found.uses.names.contains("vault"));
        assert_eq!(uses(&path, &|| true).unwrap_err(), "it was stopped");
        assert!(uses(Path::new("/nonexistent.jar"), &|| false).is_err());
        // It opens, and no read of it succeeds.
        assert!(uses(d.path(), &|| false).is_err());
        // What isn't a zip never will be one.
        std::fs::write(&path, "no zip").unwrap();
        let scan = uses(&path, &|| false).unwrap();
        assert!(scan.missed.unwrap().contains("not a zip") && scan.uses == Uses::default());
    }
}
