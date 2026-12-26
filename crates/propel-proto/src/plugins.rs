//! `load_plugins`: plugins for a server that runs already, on a control connection of its own.
//!
//! 1. The host asks ([`crate::control::Op::LoadPlugins`]) with the list of files.
//! 2. The guest answers [`crate::control::Event::Send`], or an error.
//! 3. The host sends the files' bytes in the list's order, with nothing between or after them.
//! 4. The guest checks every sha256 and has the agent in the server's JVM load them (`guest/load`).
//!    If the server isn't what it was after that, and no better, the last lines that it logged since step
//!    2 come first ([`crate::control::Event::Log`], at most [`LOG_LINES`] from the last [`LOG_BYTES`]).
//! 5. Its reply is a [`LoadPluginsResult`].
//!
//! Two things matter of a load that came to nothing, and [`NotLoaded`] says both: whether the server is
//! still what it was, and whether it is the plugins' doing. Only both together are in the nature of the
//! plugins: the files were looked at, and no such server takes them. That plugins failed, or ended the server, says no more
//! than whom to look at first; an outage may be behind it, or a guest short of memory. An error reply, at
//! whatever step, means that nothing was changed and that it isn't the plugins: no agent, no room, a
//! damaged file.
//!
//! A server that runs them isn't always the one that a start with them would have given. The agent says
//! what it sees of that, in lists that have nothing in common: for some of it a caller may rather
//! start the server anew ([`Loaded::unlike`]), some only a started server can tell ([`Loaded::shared`]),
//! some is about plugins from before ([`Loaded::off`]), and the rest are [`Loaded::problems`].
//!
//! An empty list of files loads nothing. It asks which plugins run, the [`Loaded::plugins`], what is
//! [`Loaded::shared`] and [`Loaded::unlike`] by now, and who is at work, the [`Loaded::busy`].

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The most that one request may carry: the files stay in the guest's RAM.
pub const MAX_BYTES: u64 = 128 << 20;
/// The most files of one request. Their list has to fit one control line.
pub const MAX_FILES: usize = 500;
/// The longest destination.
pub const MAX_DEST: usize = 255;
/// The most log lines that come with a load that failed.
pub const LOG_LINES: usize = 100;
/// How far back they reach: stack traces have long lines.
pub const LOG_BYTES: u64 = 64 << 10;
/// Where a server's plugins and their files are, relative to its directory.
pub const DIR: &str = "plugins/";

/// One file of a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFile {
    /// Relative to the server's directory: `plugins/Foo.jar` is a plugin, `plugins/Foo/config.yml` a
    /// file for one ([`dest_problem`] checks it).
    pub dest: String,
    pub bytes: u64,
    /// 64 lowercase hex digits.
    pub sha256: String,
}

/// One plugin that runs now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedPlugin {
    pub name: String,
    pub version: String,
}

/// What became of a request whose files the server's agent had.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadPluginsResult {
    Loaded(Loaded),
    NotLoaded(NotLoaded),
}

/// They run, and have for a tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loaded {
    /// In the order they were enabled in.
    pub plugins: Vec<LoadedPlugin>,
    /// What may be otherwise than after a start with them, a line each: the errors they logged as they
    /// loaded, orders between plugins that came too late, and what they do that comes too late now.
    pub problems: Vec<String>,
    /// The commands that more than one plugin wants, by their names. Which of them gets one may be otherwise after
    /// a start: a build compares. In a server that plugins were loaded into, only those that the last load or what
    /// came after it has touched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<Shared>,
    /// What makes it another server than the one of a start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlike: Vec<Unlike>,
    /// The plugins from before that don't run, by name. They didn't before either, but may at a start with
    /// the new ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub off: Vec<String>,
    /// The plugins that have work running aside, by name, as far as they gave it to Bukkit's scheduler.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub busy: Vec<String>,
    /// From the last byte received to the tick after the plugins were enabled.
    pub load_ms: u64,
}

/// A command that more than one plugin wants, or one that doesn't get it. One has it, and the others have it with
/// their prefix alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shared {
    /// Without its slash.
    pub command: String,
    /// The plugin that gets it, by name. Empty: the server itself, or nobody. [`Shared::UNKNOWN`]: nothing tells.
    pub has: String,
    /// All that want it, by name, and how each came to it, in the agent's words.
    pub of: BTreeMap<String, String>,
}

impl Shared {
    pub const UNKNOWN: &str = "?";
}

/// Why a server isn't the one that a start with the plugins gives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unlike {
    /// Which of the new ones it is about, by name. Empty if nobody knows.
    pub plugin: String,
    pub what: String,
    /// The others that have a part in it, by name: without them, or beside other versions of them, it may not be so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub beside: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotLoaded {
    pub why: String,
    /// The plugin that it is about, by name, if it is about one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// The server may have a part of them, and is no use any more. Else it is as it was.
    pub changed: bool,
    /// The plugins' doing, as far as that can be told: never when it only took too long. Such a server
    /// does the same with the same files again if it wasn't changed, else it may.
    pub theirs: bool,
}

/// Whether `dest` is a plugin's jar rather than a file for one: Paper only looks for those directly
/// in `plugins/`.
pub fn is_jar(dest: &str) -> bool {
    dest.strip_prefix(DIR)
        .is_some_and(|name| !name.contains('/') && ends_with_jar(name))
}

fn ends_with_jar(name: &str) -> bool {
    name.len() > 4
        && name
            .get(name.len() - 4..)
            .is_some_and(|e| e.eq_ignore_ascii_case(".jar"))
}

/// Whether `dest` is in the folder whose files a starting server moves into `plugins/`.
pub fn is_update(dest: &str) -> bool {
    let first = dest.strip_prefix(DIR).and_then(|name| name.split('/').next());
    first.is_some_and(|d| d.eq_ignore_ascii_case("update"))
}

/// Why a running server can't be given a file at `dest`, if so.
pub fn dest_problem(dest: &str) -> Option<String> {
    let problem = |why: &str| Some(format!("{dest:?} {why}"));
    let Some(rest) = dest.strip_prefix(DIR) else {
        return problem("isn't in plugins/");
    };
    let plain = !rest.contains('\\')
        && !rest.chars().any(char::is_control)
        && rest.split('/').all(|c| !matches!(c, "" | "." | ".."));
    if !plain || dest.len() > MAX_DEST {
        return problem("isn't a plain path");
    }
    if is_update(dest) {
        return problem("is something only a starting server takes");
    }
    // Paper takes `.jar` as it stands there and no other spelling.
    if is_jar(dest) && !dest.ends_with(".jar") {
        return problem("has to end in .jar");
    }
    None
}

/// Why files at `dests` can't be one request, whatever is in them, if so.
pub fn dests_problem(dests: &[&str]) -> Option<String> {
    if !dests.iter().any(|d| is_jar(d)) {
        return Some("there is no plugin to load".into());
    }
    if dests.len() > MAX_FILES {
        return Some(format!(
            "{} files are more than the {MAX_FILES} a running server takes at once",
            dests.len()
        ));
    }
    if let Some(p) = dests.iter().find_map(|d| dest_problem(d)) {
        return Some(p);
    }
    let mut dests = dests.to_vec();
    dests.sort_unstable();
    for (i, d) in dests.iter().enumerate() {
        let inside = |later: &&str| {
            later
                .strip_prefix(*d)
                .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        };
        if let Some(other) = dests[i + 1..].iter().find(|l| inside(l)) {
            return Some(format!("{d:?} and {other:?} can't both be there"));
        }
    }
    None
}

/// Why `files` can't be one request, if so.
pub fn request_problem(files: &[PluginFile]) -> Option<String> {
    let dests: Vec<&str> = files.iter().map(|f| f.dest.as_str()).collect();
    if let Some(p) = dests_problem(&dests) {
        return Some(p);
    }
    let total = files.iter().fold(0u64, |n, f| n.saturating_add(f.bytes));
    (total > MAX_BYTES).then(|| {
        format!(
            "{} MiB of plugins and files are more than the {} MiB a running server takes",
            total.div_ceil(1 << 20),
            MAX_BYTES >> 20
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dest: &str, bytes: u64) -> PluginFile {
        PluginFile {
            dest: dest.into(),
            bytes,
            sha256: "0".repeat(64),
        }
    }

    #[test]
    fn a_jar_directly_in_plugins_is_a_plugin() {
        for yes in ["plugins/A.jar", "plugins/a b-1.0.jar", "plugins/A.JAR"] {
            assert!(is_jar(yes), "{yes}");
        }
        for no in [
            "plugins/A/lib.jar",
            "plugins/A/config.yml",
            "A.jar",
            "plugins/.jar",
            "plugins/é.yml",
        ] {
            assert!(!is_jar(no), "{no}");
        }
    }

    #[test]
    fn a_destination_is_a_plain_path_in_plugins() {
        for ok in [
            "plugins/A.jar",
            "plugins/A/config.yml",
            "plugins/A/libs/x.jar",
            "plugins/updates/x",
            "plugins/.x/y",
        ] {
            assert_eq!(dest_problem(ok), None);
        }
        for (bad, why) in [
            ("config/x.yml", "isn't in plugins/"),
            ("/plugins/A.jar", "isn't in plugins/"),
            ("plugins/", "plain path"),
            ("plugins//A.jar", "plain path"),
            ("plugins/../paper.jar", "plain path"),
            ("plugins/./A.jar", "plain path"),
            ("plugins/A\\b.jar", "plain path"),
            ("plugins/A\n.jar", "plain path"),
            ("plugins/update/A.jar", "only a starting server"),
            ("plugins/A.Jar", "has to end in .jar"),
        ] {
            let p = dest_problem(bad).unwrap();
            assert!(p.contains(why) && p.contains(&format!("{bad:?}")), "{p}");
        }
        let long = format!("plugins/{}", "x".repeat(MAX_DEST));
        assert!(dest_problem(&long).unwrap().contains("plain path"));
    }

    #[test]
    fn a_request_has_a_plugin_and_fits() {
        let jar = file("plugins/A.jar", 5);
        assert_eq!(
            request_problem(&[jar.clone(), file("plugins/A/config.yml", 1)]),
            None
        );
        for (files, why) in [
            (vec![], "no plugin"),
            (vec![file("plugins/A/config.yml", 1)], "no plugin"),
            (vec![jar.clone(), file("x.yml", 1)], "isn't in plugins/"),
            (vec![jar.clone(), jar.clone()], "can't both"),
            (
                vec![
                    jar.clone(),
                    file("plugins/A", 1),
                    file("plugins/A-b", 1),
                    file("plugins/A/config.yml", 1),
                ],
                "\"plugins/A\" and \"plugins/A/config.yml\" can't both",
            ),
            (vec![jar.clone(), file("plugins/B.jar", MAX_BYTES)], "129 MiB"),
            (
                vec![jar.clone(), file("plugins/B.jar", u64::MAX)],
                "MiB a running server takes",
            ),
        ] {
            let p = request_problem(&files).unwrap();
            assert!(p.contains(why), "{p}");
        }
        // The longest names, of characters that JSON writes as two.
        let most: Vec<_> = (0..MAX_FILES)
            .map(|i| file(&format!("plugins/{i:03}{}.jar", "\"".repeat(MAX_DEST - 15)), 1))
            .collect();
        assert_eq!(request_problem(&most), None);
        assert!(crate::control::encoded_len(&most) < crate::control::REPLY_BUDGET);
        let more: Vec<_> = (0..=MAX_FILES)
            .map(|i| file(&format!("plugins/{i}.jar"), 1))
            .collect();
        assert!(request_problem(&more).unwrap().contains("501 files"));
    }
}
