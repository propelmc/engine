//! Which other plugins a plugin's code asks for, whatever its `plugin.yml` says of them: whom it looks for by
//! name, and whose classes it uses. A server doesn't mind either, so nobody may have noticed.
//!
//! This reads the constants of its classes, not their code. So it is a guess: a class that calls
//! `getPlugin("Vault")` for a command only, when all plugins run, counts as well, and a name that a class
//! gets from another one doesn't. Nor does it see into jars within the jar.

use super::{Jar, PluginInfo, plugin_key};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::io::{Read, Seek};
use std::path::Path;

/// What a plugin's code asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uses {
    /// The words in the classes that look for a plugin by its name, as [`plugin_key`]s.
    names: BTreeSet<String>,
    /// The packages of the classes that its own use and the jar doesn't have.
    packages: BTreeSet<String>,
}

impl Uses {
    #[cfg(test)]
    pub fn by_name(names: Vec<String>) -> Uses {
        Uses {
            names: names.into_iter().collect(),
            ..Uses::default()
        }
    }

    /// Whether it asks for the plugin `other`.
    pub fn asks_for(&self, other: &PluginInfo) -> bool {
        let is_named = |name: &String| self.names.contains(name);
        is_named(&plugin_key(&other.name))
            || other.provides.iter().any(is_named)
            || self.packages.iter().any(|p| is_within(p, home(&other.package)))
    }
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

/// What the plugin in the jar at `path` asks for, or why that can't be read.
pub fn uses(path: &Path) -> Result<Uses, String> {
    uses_in(super::open(path)?)
}

fn uses_in<R: Read + Seek>(mut jar: Jar<R>) -> Result<Uses, String> {
    let own: HashSet<String> = jar.names().filter_map(class_of).map(str::to_owned).collect();
    let (mut found, mut read) = (Uses::default(), 0);
    let is_class = |name: &str| class_of(name).is_some();
    jar.read_each(is_class, MAX_CLASS, |name, body| {
        read += body.len() as u64;
        if read > MAX_CLASSES {
            return Err("its classes are too much to read".into());
        }
        let constants = Constants::of(body).ok_or_else(|| format!("{name} isn't a class"))?;
        for class in constants.classes().filter(|c| !own.contains(*c)) {
            if let Some((package, _)) = class.rsplit_once('/') {
                found.packages.insert(package.replace('/', "."));
            }
        }
        if constants.looks_for_plugins() {
            let names = constants.strings().filter(|s| is_name(s));
            found.names.extend(names.map(plugin_key));
        }
        Ok(())
    })?;
    Ok(found)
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
            &["Essentials"],
            &[],
        );
        let jar = zip(&[
            ("me/mine/Hook.class", &hook, true),
            ("me/mine/Mine.class", &enabled, false),
            ("me/mine/Talks.class", &talks, true),
            ("META-INF/versions/21/me/mine/Shaded.class", &shared, true),
            ("plugin.yml", b"name: Mine", false),
        ]);
        let uses = uses_in(Jar::open(Cursor::new(jar)).unwrap()).unwrap();
        for (other, asks) in [
            (plugin("Vault", "net.vault.Vault", &[]), true),
            (plugin("my_core", "core.Core", &[]), true),
            (plugin("NewShop", "x.y.Shop", &["Shop"]), true),
            (plugin("Papi", "me.clip.papi.Plugin", &[]), true),
            // Its other classes are beside those for this kind of server.
            (plugin("WE", "me.sk.we.bukkit.Plugin", &[]), true),
            (plugin("Clip", "me.clip.Plugin", &[]), true),
            (plugin("Cl", "me.cl.Plugin", &[]), false),
            (plugin("Towny", "a.b.Towny", &[]), false),
            (plugin("Essentials", "a.b.Ess", &[]), false),
            // One word is too little to go by, and none is nothing.
            (plugin("Me", "me.Plugin", &[]), false),
            (plugin("Bare", "Plugin", &[]), false),
        ] {
            assert_eq!(uses.asks_for(&other), asks, "{}: {uses:?}", other.name);
        }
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
            let jar = zip(&[("a/B.class", body, false)]);
            let e = uses_in(Jar::open(Cursor::new(jar)).unwrap()).unwrap_err();
            assert_eq!(e, "a/B.class isn't a class", "{what}");
        }
        assert!(uses(Path::new("/nonexistent.jar")).is_err());
    }
}
