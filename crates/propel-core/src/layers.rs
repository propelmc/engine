//! Layered builds: which plugins a build may load into a server that runs already, instead of starting
//! the whole server anew. This decides, on facts alone; `crate::build::layered` does it.
//!
//! A *base* is a snapshot of a recipe's server without some of its plugins. A build that finds one whose
//! plugins are all in its recipe, as they are there, restores it, loads the others into it (the *late*
//! plugins, [`crate::late_plugins`]) and makes its snapshot of that. The result must be the server that
//! a start would have given, as far as a user can tell. So whatever is in doubt is built whole, and
//! [`Whole`] says why.
//!
//! - A plugin is its jar and the recipe's files in its data folder: a changed `config.yml` makes it another
//!   one. A file in `plugins/` that is no plugin's has to be the same in the base.
//! - Whoever comes after a late plugin is late too ([`Plugin::why_after`]): because one of the two says so
//!   (`depend`, `softdepend`, `loadbefore`), because its code asks for that one ([`crate::jar::uses`]), or
//!   because it was off in a server without it. The others found their server as a start gives it.
//! - Some plugins only a starting server can load, and some may want a network that only a bake has
//!   ([`Plugin::stays`]). They belong in the base, with whatever they come after.
//! - And so, for a while, does one that didn't do when it was loaded late ([`Record::failed`]).
//! - All plugins run in a base, and in what is made of one. Whether a plugin that is off after a start would be
//!   off after the next one, beside another version of a plugin, only that start can show
//!   ([`Record::is_off`]). So as long as there is such a one every build is whole, and looks again.
//! - Which of the plugins that have the same command gets it can only be told from a start too, one of the same
//!   plugins ([`Record::gave`]). The build compares, as it needs a server with the late ones for that. What two in the
//!   base share it knows from the base ([`BaseOf::shared`]).
//!
//! What a store remembers of a server ([`Record`]) is what its builds have shown, whichever recipes and
//! branches of it they were of: which version of each plugin was the last, how all of them ran after a start, and
//! what didn't work. Of the last nothing is for good: it is tried again, after an hour, after two if it fails again, and
//! so on, each day at the latest. Once it works, that is forgotten.
//!
//! Which base is made ([`Choice::wanted`]) follows from that: one without the plugins that changed in the last
//! [`KEEPS_CHANGING`] builds, if none does or [`TOO_MANY`] are loaded into that for nothing: making one takes a
//! whole build. The first build of a server has nothing to go by, so a server that is built once never gets
//! one.
//!
//! A recipe's warmup lines are for the late plugins as much as for the server, so a base goes without them, and
//! the build that makes a snapshot of it sends them. What such a line says may matter from the first tick on
//! (`gamerule doMobSpawning false`). So a base for a recipe with some is taken as soon as it is ready
//! ([`base_recipe`]), and serves no recipe without.

use crate::digest::{Digest, Sha256Hex};
use crate::jar::uses::Uses;
use crate::jar::{PluginInfo, plugin_key};
use crate::manifest::Manifest;
use crate::recipe::ReadyCondition;
use crate::resolved::ResolvedRecipe;
use crate::store::Store;
use jiff::{SignedDuration, Timestamp};
use propel_proto::api::Layering;
use propel_proto::plugins::{self, LoadedPlugin, MAX_BYTES, MAX_FILES, Shared};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// For how many builds a plugin that changed is left out of a base.
pub const KEEPS_CHANGING: u64 = 5;
/// How many plugins that don't change any more have to be loaded late before another base is worth it.
const TOO_MANY: usize = 3;
/// Of how many sets of plugins a store remembers how they ran: those of a server's recipes, and of some that
/// somebody tries out.
const RUNS_KEPT: usize = 8;
/// How long what didn't work isn't tried again: it may have been an outage's doing. Each time that it doesn't
/// work again it is twice as long, up to [`LONGEST`].
const FIRST_FOR: SignedDuration = SignedDuration::from_hours(1);
const LONGEST: SignedDuration = SignedDuration::from_hours(24);
/// For how many builds, and how long, a plugin is remembered that they don't have: another recipe of the same
/// server may.
const GONE_FOR: (u64, SignedDuration) = (50, SignedDuration::from_hours(30 * 24));
/// How many bases a store keeps, of whichever servers: enough for two recipes that are built in turn.
pub const MAX_BASES: usize = 2;
/// How long a base is kept that no build uses: a weekend.
const BASE_UNUSED_FOR: SignedDuration = SignedDuration::from_hours(72);
/// How long is remembered what a server's builds were like.
pub const RECORD_KEPT: std::time::Duration = std::time::Duration::from_secs(30 * 86_400);
/// Files outside `plugins/` that a server reads once, when all its plugins run.
const READ_AFTER_PLUGINS: [&str; 2] = ["permissions.yml", "help.yml"];

/// The key in a manifest's `extra` that makes it a base's ([`BaseOf`]).
const BASE: &str = "base";
/// The key there of how a build made the snapshot ([`Layering`]).
pub const LAYERING: &str = "layering";

/// What a base is one of: Propel's own snapshot, made for the next builds and removed when they don't need it.
/// Another one with the same `server`, `with`, `without` and `at_ready` takes its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseOf {
    /// Whose it is ([`server_key`]).
    pub server: Digest,
    /// The names of the plugins that it has, all of which run in it.
    pub with: Vec<String>,
    /// Those of the plugins that a build is to load into it.
    pub without: Vec<String>,
    /// It was taken as soon as it was ready ([`is_taken_at_ready`]).
    pub at_ready: bool,
    /// Where its log stood when it was ready.
    pub log_ready: u64,
    /// The commands that more than one of its plugins wants, as its start gave them.
    pub shared: Vec<Shared>,
}

impl BaseOf {
    /// `m`'s, if it is a base.
    pub fn read(m: &Manifest) -> Option<BaseOf> {
        serde_json::from_value(m.extra.get(BASE)?.clone()).ok()
    }

    /// What is to be in the `extra` of a base's manifest.
    pub fn mark(&self) -> Map<String, Value> {
        Map::from_iter([(BASE.to_owned(), json!(self))])
    }

    /// Makes `m` what somebody asked for themselves, which was made of a base.
    pub fn unmark(m: &mut Manifest) {
        m.extra.remove(BASE);
    }

    /// The same for all bases of which a store needs one.
    fn kind(&self) -> Digest {
        digest(&(&self.server, &self.with, &self.without, self.at_ready))
    }
}

/// Whether `m` is a base ([`BaseOf`]).
pub fn is_base(m: &Manifest) -> bool {
    m.extra.contains_key(BASE)
}

/// How a build made `m`, if that says so.
pub fn layering(m: &Manifest) -> Option<Layering> {
    serde_json::from_value(m.extra.get(LAYERING)?.clone()).ok()
}

/// Whether some of its plugins were loaded late.
pub fn is_layered(m: &Manifest) -> bool {
    layering(m).is_some_and(|l| l.used)
}

/// Why a build is whole, as a word for programs ([`Layering::reason`]). `docs/recipe.md` says what each
/// means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    FirstBuild,
    NoBase,
    BaseNotMade,
    NoRoom,
    NeedsStart,
    NeedsBake,
    LoadFailed,
    Refused,
    WarmupFailed,
    ShortOfMemory,
    PluginOff,
    FailedBefore,
    BaseFailed,
    SnapshotFailed,
    TooBig,
    PluginFiles,
    UpdateFolder,
    UnclearPlugin,
    ReadyLog,
    JavaArgs,
    ServerFiles,
    ServerType,
    Backend,
    Disabled,
}

impl Reason {
    pub const ALL: [Reason; 24] = [
        Reason::FirstBuild,
        Reason::NoBase,
        Reason::BaseNotMade,
        Reason::NoRoom,
        Reason::NeedsStart,
        Reason::NeedsBake,
        Reason::LoadFailed,
        Reason::Refused,
        Reason::WarmupFailed,
        Reason::ShortOfMemory,
        Reason::PluginOff,
        Reason::FailedBefore,
        Reason::BaseFailed,
        Reason::SnapshotFailed,
        Reason::TooBig,
        Reason::PluginFiles,
        Reason::UpdateFolder,
        Reason::UnclearPlugin,
        Reason::ReadyLog,
        Reason::JavaArgs,
        Reason::ServerFiles,
        Reason::ServerType,
        Reason::Backend,
        Reason::Disabled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::FirstBuild => "first_build",
            Reason::NoBase => "no_base",
            Reason::BaseNotMade => "base_not_made",
            Reason::NoRoom => "no_room",
            Reason::NeedsStart => "needs_start",
            Reason::NeedsBake => "needs_bake",
            Reason::LoadFailed => "load_failed",
            Reason::Refused => "refused",
            Reason::WarmupFailed => "warmup_failed",
            Reason::ShortOfMemory => "short_of_memory",
            Reason::PluginOff => "plugin_off",
            Reason::FailedBefore => "failed_before",
            Reason::BaseFailed => "base_failed",
            Reason::SnapshotFailed => "snapshot_failed",
            Reason::TooBig => "too_big",
            Reason::PluginFiles => "plugin_files",
            Reason::UpdateFolder => "update_folder",
            Reason::UnclearPlugin => "unclear_plugin",
            Reason::ReadyLog => "ready_log",
            Reason::JavaArgs => "java_args",
            Reason::ServerFiles => "server_files",
            Reason::ServerType => "server_type",
            Reason::Backend => "backend",
            Reason::Disabled => Layering::DISABLED,
        }
    }

    /// Whether whoever builds should hear of it. Not where there is nothing to do about it, or it is what
    /// they asked for.
    pub fn is_worth_saying(self) -> bool {
        !matches!(
            self,
            Reason::FirstBuild | Reason::ServerType | Reason::Backend | Reason::Disabled
        )
    }
}

/// Why the build that `l` tells of was whole, in a sentence, if that is worth saying: a reason that this
/// version doesn't know is.
pub fn worth_saying(l: &Layering) -> Option<&str> {
    let reason = l.reason.as_deref().filter(|_| !l.used)?;
    let known = Reason::ALL.into_iter().find(|r| r.as_str() == reason);
    let detail = l.detail.as_deref().unwrap_or(reason);
    known.is_none_or(Reason::is_worth_saying).then_some(detail)
}

/// That a build is whole, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Whole {
    pub reason: Reason,
    /// A sentence for people.
    pub detail: String,
}

impl Whole {
    pub fn new(reason: Reason, detail: impl Into<String>) -> Whole {
        Whole {
            reason,
            detail: detail.into(),
        }
    }

    /// Somebody wants it so.
    pub fn disabled() -> Whole {
        Whole::new(Reason::Disabled, "snapshot.layers is false")
    }

    pub fn layering(&self) -> Layering {
        Layering {
            reason: Some(self.reason.as_str().into()),
            detail: Some(self.detail.clone()),
            lacked_memory: crate::boot::says_more_memory(&self.detail),
            ..Layering::default()
        }
    }
}

/// One plugin of a recipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    pub info: PluginInfo,
    /// Its jar and its files, by where they go.
    pub files: BTreeMap<String, Sha256Hex>,
    pub bytes: u64,
    /// Why it can't be loaded late.
    pub stays: Option<Whole>,
    /// Whom its code asks for.
    uses: Uses,
    /// The [`plugin_key`]s of those that it was off without ([`Record::off`]).
    needs: BTreeSet<String>,
}

impl Plugin {
    fn is_called(&self, name: &str) -> bool {
        plugin_key(&self.info.name) == name || self.info.provides.iter().any(|p| p == name)
    }

    /// Whether a starting server loads it before `other` because one of them says so.
    fn goes_before(&self, other: &Plugin) -> bool {
        other.info.after.iter().any(|n| self.is_called(n))
            || self.info.before.iter().any(|n| other.is_called(n))
    }

    /// Why it has to find `other` as a start has it, if it has to. What follows is that one's name.
    fn why_after(&self, other: &Plugin) -> Option<&'static str> {
        if other.goes_before(self) {
            Some("it loads after")
        } else if self.needs.iter().any(|n| other.is_called(n)) {
            Some("it was off in a server without")
        } else {
            self.asks_for(other).then_some("its code asks for")
        }
    }

    fn asks_for(&self, other: &Plugin) -> bool {
        self.uses.asks_for(&other.info, &other.uses)
    }

    /// Its version.
    fn digest(&self) -> Digest {
        digest(&self.files)
    }
}

fn digest<T: Serialize>(value: &T) -> Digest {
    crate::jcs::digest(value).expect("paths and digests are JCS-safe")
}

/// The plugins of a recipe, by [`plugin_key`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plugins {
    list: BTreeMap<String, Plugin>,
    /// What else is in `plugins/`.
    rest: BTreeMap<String, Sha256Hex>,
}

/// What has to be known of a recipe's plugins beyond the recipe.
pub trait Jars {
    /// What the jar with this content says of itself.
    fn info(&self, jar: &Sha256Hex) -> Result<PluginInfo, String>;
    /// Which plugins its code asks for, as far as the jar shows it; or why it can't be read now.
    fn uses(&self, jar: &Sha256Hex) -> Result<Uses, String>;
    fn bytes(&self, file: &Sha256Hex) -> u64;
    /// Whether the jar is somebody else's: the recipe has it from the net, not from its own directory.
    fn is_from_afar(&self, jar: &Sha256Hex) -> bool;
}

impl Plugins {
    /// What `r` has in `plugins/`, or why that isn't clear enough.
    pub fn of(r: &ResolvedRecipe, jars: &dyn Jars) -> Result<Plugins, Whole> {
        let mut list = BTreeMap::new();
        let mut rest = BTreeMap::new();
        for a in &r.artifacts {
            let Some(name) = a.dest.strip_prefix(plugins::DIR) else {
                continue;
            };
            if plugins::is_update(&a.dest) {
                return Err(Whole::new(
                    Reason::UpdateFolder,
                    format!("only a starting server takes {}", a.dest),
                ));
            }
            if !a.is_plugin_jar() {
                rest.insert(a.dest.clone(), a.sha256);
                continue;
            }
            let unclear = |e| Whole::new(Reason::UnclearPlugin, format!("{name}: {e}"));
            let info = jars.info(&a.sha256).map_err(unclear)?;
            let key = plugin_key(&info.name);
            let plugin = Plugin {
                info,
                files: BTreeMap::from([(a.dest.clone(), a.sha256)]),
                bytes: 0,
                stays: None,
                uses: jars.uses(&a.sha256).map_err(unclear)?,
                needs: BTreeSet::new(),
            };
            if list.insert(key, plugin).is_some() {
                return Err(Whole::new(
                    Reason::UnclearPlugin,
                    format!("{name} is there twice"),
                ));
            }
        }
        for p in list.values_mut() {
            let folder = format!("{}{}/", plugins::DIR, p.info.name);
            p.files
                .extend(rest.extract_if(.., |dest, _| dest.starts_with(&folder)));
            p.bytes = p.files.values().map(|f| jars.bytes(f)).sum();
            p.stays = stays(p, r, jars);
        }
        Ok(Plugins { list, rest })
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The plugins called `keys`, by their own names.
    pub fn names(&self, keys: &BTreeSet<String>) -> Vec<String> {
        keys.iter().map(|k| self.list[k].info.name.clone()).collect()
    }

    /// Of all.
    pub fn all_names(&self) -> Vec<String> {
        self.list.values().map(|p| p.info.name.clone()).collect()
    }

    /// The others than those called `keys`.
    pub fn without(&self, keys: &BTreeSet<String>) -> Plugins {
        let mut others = self.clone();
        others.list.retain(|k, _| !keys.contains(k));
        others
    }

    /// The files of the plugins called `keys`, by where they go.
    pub fn files(&self, keys: &BTreeSet<String>) -> BTreeMap<String, Sha256Hex> {
        keys.iter()
            .flat_map(|k| &self.list[k].files)
            .map(|(dest, sha)| (dest.clone(), *sha))
            .collect()
    }

    /// `some`, and whoever comes after one of these.
    fn with_dependents(&self, mut some: BTreeSet<String>) -> BTreeSet<String> {
        loop {
            let is_after = |p: &Plugin| some.iter().any(|s| p.why_after(&self.list[s]).is_some());
            let more: Vec<_> = self
                .list
                .iter()
                .filter(|(k, p)| !some.contains(*k) && is_after(p))
                .map(|(k, _)| k.clone())
                .collect();
            if more.is_empty() {
                return some;
            }
            some.extend(more);
        }
    }

    /// Why the plugin called `key` can't be late, or somebody who then would be too.
    fn stays(&self, key: &str) -> Option<Whole> {
        if let Some(own) = &self.list[key].stays {
            return Some(own.clone());
        }
        let first = &self.list[key];
        let late = self.with_dependents(BTreeSet::from([key.to_owned()]));
        let (p, mut why) = late.iter().find_map(|k| {
            let p = &self.list[k];
            Some((p, p.stays.clone()?))
        })?;
        let link = p.why_after(first).unwrap_or("it comes after");
        why.detail = format!("{}, and {link} {}", why.detail, first.info.name);
        Some(why)
    }

    /// Those that aren't among the plugins that a server says it runs.
    pub fn off(&self, running: &[LoadedPlugin]) -> BTreeSet<String> {
        let running: BTreeSet<_> = running.iter().map(|p| plugin_key(&p.name)).collect();
        let is_off = |k: &&String| !running.contains(*k);
        self.list.keys().filter(is_off).cloned().collect()
    }

    /// Whom a starting server enables before the plugin called `key`, whatever their files are called: because
    /// one says so, or one of those in between; or as they come before the worlds, and that one after.
    fn enabled_before(&self, key: &str) -> BTreeSet<&str> {
        let mut before = self.named_before(key);
        if !self.list[key].info.is_early {
            let early = self.list.iter().filter(|(_, p)| p.info.is_early);
            before.extend(early.map(|(k, _)| k.as_str()));
        }
        before
    }

    /// Those of them that one says it of, or one of those in between.
    fn named_before(&self, key: &str) -> BTreeSet<&str> {
        let mut before = BTreeSet::new();
        let mut open = vec![&self.list[key]];
        while let Some(p) = open.pop() {
            let direct = self.list.iter().filter(|(_, other)| other.goes_before(p));
            for (k, other) in direct {
                if before.insert(k.as_str()) {
                    open.push(other);
                }
            }
        }
        before
    }

    /// The name of one of the plugins called `late` that a starting server enables after one of `shared`'s, because of
    /// what they say of each other. It enables that one earlier than without it, and maybe before another one of them.
    pub fn moves(&self, late: &BTreeSet<String>, shared: &Shared) -> Option<String> {
        let of: BTreeSet<_> = shared.of.keys().map(|name| plugin_key(name)).collect();
        let is_after = |k: &&String| self.named_before(k).iter().any(|b| of.contains(*b));
        late.iter().find(is_after).map(|k| self.list[k].info.name.clone())
    }

    /// Of the plugins called `late`, those whose code asks for one that isn't, though nothing says that this one
    /// comes first at a start; and what that means, in a sentence each. They find it running, always.
    pub fn undeclared(&self, late: &BTreeSet<String>) -> Vec<String> {
        let mut all = Vec::new();
        for k in late {
            let (p, before) = (&self.list[k], self.enabled_before(k));
            let earlier = self.list.iter().filter(|(e, _)| !late.contains(*e));
            for (_, e) in earlier.filter(|(k, e)| !before.contains(k.as_str()) && p.asks_for(e)) {
                let (p, e) = (&p.info.name, &e.info.name);
                all.push(format!(
                    "{p} uses {e}, which its plugin.yml doesn't name: at a start {p} may come first"
                ));
            }
        }
        all
    }

    /// The keys of those that may have logged `entry`, a message with the lines of its stack trace: whose
    /// logger it is, else whom the message names, else whose code the trace goes through first. None: that
    /// can't be told.
    pub fn logged_by(&self, entry: &[String]) -> BTreeSet<&str> {
        let who = |is_one: &dyn Fn(&Plugin) -> bool| -> BTreeSet<&str> {
            let some = self.list.iter().filter(|(_, p)| is_one(p));
            some.map(|(k, _)| k.as_str()).collect()
        };
        let message = entry.first().map_or("", |l| l.as_str());
        // `[12:00:00 WARN]: [Shop] it says`
        let logger = message
            .split_once("]: [")
            .and_then(|(_, rest)| rest.split_once(']'));
        let is_its = |p: &Plugin| {
            let name = p.info.prefix.as_deref().unwrap_or(&p.info.name);
            logger.is_some_and(|(l, _)| l == name || p.uses.has_class(l))
        };
        let is_word = |c: char| c.is_alphanumeric() || "_.-".contains(c);
        let is_named = |p: &Plugin| message.split(|c| !is_word(c)).any(|w| w == p.info.name);
        // `at Shop-1.0.jar//com.shop.Shop.onEnable(Shop.java:12)`
        let through = |line: &String| {
            let (jar, _) = line.trim_start().strip_prefix("at ")?.split_once("//")?;
            let jar = format!("{}{jar}", plugins::DIR);
            let its = who(&|p| p.files.contains_key(&jar));
            (!its.is_empty()).then_some(its)
        };
        [who(&is_its), who(&is_named)]
            .into_iter()
            .find(|some| !some.is_empty())
            .or_else(|| entry.iter().find_map(through))
            .unwrap_or_default()
    }

    /// The same for all recipes with these plugins, in whichever versions, and for no other.
    pub fn line_up(&self) -> Digest {
        digest(&self.list.keys().collect::<Vec<_>>())
    }

    /// Whether `newer` has another version of one of these plugins, or of a file that is nobody's.
    pub fn is_outdated_by(&self, newer: &Plugins) -> bool {
        let theirs: BTreeMap<_, _> = newer.digests().collect();
        self.digests()
            .any(|(what, d)| theirs.get(what).is_some_and(|t| *t != d))
    }

    /// The version of each plugin, by its key, and of each file that is nobody's, by where it goes.
    fn digests(&self) -> impl Iterator<Item = (&str, Digest)> {
        let plugins = self.list.iter().map(|(k, p)| (&**k, p.digest()));
        plugins.chain(self.rest.iter().map(|(dest, sha)| (&**dest, digest(sha))))
    }

    /// Those that `base` doesn't have.
    pub fn missing_in(&self, base: &Plugins) -> BTreeSet<String> {
        let is_missing = |k: &&String| !base.list.contains_key(*k);
        self.list.keys().filter(is_missing).cloned().collect()
    }

    /// Those that would be loaded into `base`, if it is one for these plugins.
    pub fn late_on(&self, base: &Plugins) -> Option<BTreeSet<String>> {
        let is_same = |(k, p): (&String, &Plugin)| self.list.get(k).is_some_and(|mine| mine.files == p.files);
        if self.rest != base.rest || !base.list.iter().all(is_same) {
            return None;
        }
        let late = self.missing_in(base);
        let ok =
            self.with_dependents(late.clone()) == late && late.iter().all(|k| self.list[k].stays.is_none());
        ok.then_some(late)
    }

    fn fit_one_request(&self, keys: &BTreeSet<String>) -> bool {
        let some = || keys.iter().map(|k| &self.list[k]);
        some().map(|p| p.bytes).sum::<u64>() <= MAX_BYTES
            && some().map(|p| p.files.len()).sum::<usize>() <= MAX_FILES
    }
}

/// [`Plugin::stays`] of `p`, whose files are known.
fn stays(p: &Plugin, r: &ResolvedRecipe, jars: &dyn Jars) -> Option<Whole> {
    let name = &p.info.name;
    if let Some(why) = &p.info.needs_start {
        return Some(Whole::new(Reason::NeedsStart, format!("{name}: {why}")));
    }
    let may_download = p.info.has_libraries
        || p.files
            .iter()
            .any(|(d, s)| plugins::is_jar(d) && jars.is_from_afar(s));
    if r.only_a_bake_is_online() && may_download {
        return Some(Whole::new(
            Reason::NeedsBake,
            format!("{name} may download what it needs on its first start, which only a bake lets it"),
        ));
    }
    if let Some(why) = p.files.keys().find_map(|d| plugins::dest_problem(d)) {
        return Some(Whole::new(Reason::NeedsStart, format!("{name}: {why}")));
    }
    (p.bytes > MAX_BYTES || p.files.len() > MAX_FILES).then(|| {
        Whole::new(
            Reason::TooBig,
            format!(
                "{name} is {} MiB in {} files, and a running server takes {} MiB in {MAX_FILES}",
                p.bytes >> 20,
                p.files.len(),
                MAX_BYTES >> 20
            ),
        )
    })
}

/// That a server takes no plugins once it runs, for what it says itself.
pub fn takes_none(why: &str) -> String {
    format!("this server takes no plugins once it runs: {why}")
}

/// Why no build of `r` is layered, whatever its plugins.
pub fn refusal(r: &ResolvedRecipe) -> Option<Whole> {
    let kind = &r.server.kind;
    if !kind.guest().loads_plugins_late() {
        return Some(Whole::new(
            Reason::ServerType,
            format!("a running {} server takes no plugins", kind.title()),
        ));
    }
    if r.snapshot.bake == Some(true) {
        return Some(Whole::new(Reason::NeedsBake, crate::build::ASKS_FOR_BAKE));
    }
    if matches!(r.snapshot.ready, ReadyCondition::Log(_)) {
        return Some(Whole::new(
            Reason::ReadyLog,
            "snapshot.ready waits for a line that only a start may log",
        ));
    }
    if let Some(a) = r.java.args.iter().find(|a| a.contains(plugins::DIR)) {
        return Some(Whole::new(
            Reason::JavaArgs,
            format!("java.args names a file in plugins/: {a}"),
        ));
    }
    let is_read_after = |dest: &str| READ_AFTER_PLUGINS.contains(&dest);
    let file = r.artifacts.iter().map(|a| &a.dest).find(|d| is_read_after(d));
    file.map(|file| {
        Whole::new(
            Reason::ServerFiles,
            format!("the server reads {file} once, as its plugins run"),
        )
    })
}

/// Whether a base for `r` is taken as soon as it is ready: a player's visit, the ticks after it and the settle
/// are for a server that has had the warmup lines.
pub fn is_taken_at_ready(r: &ResolvedRecipe) -> bool {
    !r.snapshot.warmup.is_empty()
}

/// The recipe of a base for `r` without the plugins that `late` are the files of. Its warmup lines may
/// be a late plugin's commands: whoever gives it its plugins sends them then, and does all that comes after.
pub fn base_recipe(r: &ResolvedRecipe, late: &BTreeMap<String, Sha256Hex>) -> ResolvedRecipe {
    let mut base = r.clone();
    base.artifacts.retain(|a| !late.contains_key(&a.dest));
    if is_taken_at_ready(r) {
        base.snapshot.warmup.clear();
        base.snapshot.warmup_join = false;
        base.snapshot.settle_ms = 0;
    }
    base
}

/// What bases and records go by: `r` but for its plugins and its warmup lines.
pub fn server_key(r: &ResolvedRecipe) -> Digest {
    let mut server = r.without_plugins();
    server.snapshot.warmup.clear();
    server.recipe_hash()
}

/// A base in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    /// The snapshot's.
    pub id: String,
    pub recipe_hash: Digest,
    pub plugins: Plugins,
    /// [`BaseOf::shared`].
    pub shared: Vec<Shared>,
}

/// A base as to whether it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    id: String,
    /// [`BaseOf::kind`], if a build can use it at all.
    of: Option<Digest>,
    made: Timestamp,
    used: Timestamp,
}

/// Of the bases among `snapshots`, those that go, in their order, and why: those that `store` keeps for
/// nothing, and if it is `short` of the room they take, the others after these. Nothing else says which.
/// `usable`: whether a build could restore it here.
pub fn surplus(
    store: &Store,
    snapshots: &[Manifest],
    usable: &dyn Fn(&Manifest) -> bool,
    now: Timestamp,
    short: bool,
) -> Vec<(String, &'static str)> {
    let of = |m: &Manifest| BaseOf::read(m).filter(|_| usable(m)).map(|b| b.kind());
    let kept = |m: &Manifest| Kept {
        id: m.id.clone(),
        of: of(m),
        made: m.created_at,
        used: crate::snapshots::last_used(store, m),
    };
    let bases = snapshots.iter().filter(|m| is_base(m)).map(kept).collect();
    surplus_of(bases, now, short)
}

fn surplus_of(mut bases: Vec<Kept>, now: Timestamp, short: bool) -> Vec<(String, &'static str)> {
    // One that was just made was never used, and the one before it a moment ago.
    bases.sort_by_key(|b| std::cmp::Reverse(b.made));
    let mut newest = BTreeSet::new();
    let mut gone = Vec::new();
    let mut kept = Vec::new();
    for b in bases {
        let why = match b.of {
            None => Some("no build can use it"),
            Some(of) if !newest.insert(of) => Some("there is a newer one"),
            _ if now.duration_since(b.used) > BASE_UNUSED_FOR => Some("no build used it for days"),
            _ => None,
        };
        match why {
            Some(why) => gone.push((b.id, why)),
            None => kept.push(b),
        }
    }
    kept.sort_by_key(|b| (b.used, b.made));
    let too_many = kept.len().saturating_sub(MAX_BASES);
    for (i, b) in kept.into_iter().enumerate() {
        if i < too_many {
            gone.push((b.id, "others were used since"));
        } else if short {
            gone.push((b.id, "the host is short of room"));
        }
    }
    gone
}

/// What a store remembers of a server ([`server_key`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// How often it was built.
    pub builds: u64,
    /// Its plugins, by their keys, and the files in `plugins/` that are nobody's, by where they go: each as
    /// the last build had it that had it at all.
    seen: BTreeMap<String, Seen>,
    /// How its plugins ran, the last of each [`Plugins::line_up`], the newest last: [`RUNS_KEPT`] at most.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    runs: Vec<Run>,
    /// What didn't work, by what it is about: a plugin loaded late ([`late`]), its work ([`work`]), a plugin in a base
    /// without another ([`in_a_base`]), a base, by its id or its recipe's hash, or the server itself ([`SERVER`]).
    trouble: BTreeMap<String, Trouble>,
    /// The runtime that it didn't work with: another one may do better.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assets: Option<Digest>,
    /// What the build that asks looks for in the log ([`Record::look_for`]).
    #[serde(skip)]
    looks_for: Option<Digest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    digest: Digest,
    /// The last build that it was new or another one in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changed: Option<u64>,
    /// The last build that had it, and when that was.
    build: u64,
    at: Timestamp,
}

/// How the plugins ran in a whole build's server, just before its snapshot: that is what a start gave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Run {
    /// [`Plugins::line_up`]: beside other plugins one may do otherwise.
    line_up: Digest,
    /// The version of each.
    plugins: BTreeMap<String, Digest>,
    #[serde(flatten)]
    ran: Ran,
}

/// What only a server that all its plugins started with can say of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ran {
    /// The plugins that didn't run, by their keys.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub off: BTreeSet<String>,
    /// The commands that more than one wants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<Shared>,
}

impl Ran {
    /// Whom the command went to that these share, if they came to it in the same ways.
    pub fn gave(&self, shared: &Shared) -> Option<&str> {
        let is_it = |s: &&Shared| s.command == shared.command && s.of == shared.of;
        self.shared.iter().find(is_it).map(|s| s.has.as_str())
    }
}

/// Something that didn't work, and isn't tried again for a while.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Trouble {
    /// What was seen.
    why: String,
    /// The version of the plugin that it was seen of, if it says nothing of others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<Digest>,
    /// The plugins that this one was off without.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    without: BTreeSet<String>,
    /// The others that had a part in it, in the version that each had, or in any (`None`). It says nothing of a server
    /// without one of them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    beside: BTreeMap<String, Option<Digest>>,
    /// Seeing it again would take a wait, or another start of the server.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    is_costly: bool,
    /// How often in a row.
    times: u32,
    until: Timestamp,
}

/// How plugins that were loaded late didn't do ([`Record::failed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// They failed, or ended the server. The next version may be better, but not if that fails too.
    Failed,
    /// The server refused them, wasn't done with them in time, or isn't the one that a start gives, as they
    /// do what belongs to a start: that is their nature, whichever version it is.
    Unfit,
}

/// What [`Record::trouble`] has of a server that takes no plugins once it runs.
const SERVER: &str = "server";
/// What it has of one that no player could join in the last whole build.
const VISIT: &str = "visit";

/// What it has of `about` for the builds alone that look for the same in the log: to others the line that was
/// found there is as good as any.
fn in_the_log(about: &str, looks_for: &Digest) -> String {
    format!("{about} log {looks_for}")
}

/// What it has of the plugin called `key`, as it was loaded late. No key has a space.
fn late(key: &str) -> String {
    format!("late {key}")
}

/// What it has of that plugin's work, which had no end.
fn work(key: &str) -> String {
    format!("work {key}")
}

/// What it has of that plugin in a base without others.
fn in_a_base(key: &str) -> String {
    format!("base {key}")
}

impl Record {
    /// Whoever asks looks for certain lines in the log (`--fail-on-log`), by the digest `patterns`.
    pub fn look_for(&mut self, patterns: Option<Digest>) {
        self.looks_for = patterns;
    }

    /// A build of the server with these plugins has succeeded. `ran`: how they did, if they started with it and
    /// anybody has looked.
    pub fn built(&mut self, now: &Plugins, ran: Option<&Ran>, t: Timestamp) {
        let changed = self.changed(now);
        self.builds += 1;
        for (what, digest) in now.digests() {
            let before = self.seen.get(what).and_then(|s| s.changed);
            let seen = Seen {
                digest,
                changed: changed.contains(what).then_some(self.builds).or(before),
                build: self.builds,
                at: t,
            };
            self.seen.insert(what.to_owned(), seen);
        }
        if let Some(ran) = ran {
            let run = Run {
                line_up: now.line_up(),
                plugins: now.list.iter().map(|(k, p)| (k.clone(), p.digest())).collect(),
                ran: ran.clone(),
            };
            self.runs.retain(|r| r.line_up != run.line_up);
            self.runs.push(run);
            let too_many = self.runs.len().saturating_sub(RUNS_KEPT);
            self.runs.drain(..too_many);
        }
        let (builds, long) = GONE_FOR;
        self.seen
            .retain(|_, s| self.builds - s.build <= builds && t.duration_since(s.at) <= long);
    }

    /// The plugins, and the files that are nobody's, that no build had before, or not like this when it last
    /// had them: none if this is the first.
    fn changed(&self, now: &Plugins) -> BTreeSet<String> {
        let is_known =
            |(what, digest): &(&str, Digest)| self.seen.get(*what).is_some_and(|s| s.digest == *digest);
        now.digests()
            .filter(|one| self.builds > 0 && !is_known(one))
            .map(|(what, _)| what.to_owned())
            .collect()
    }

    /// The plugins of `changed`, and those that changed lately: they will again, as far as that shows.
    fn keep_changing(&self, now: &Plugins, changed: &BTreeSet<String>) -> BTreeSet<String> {
        let lately = |s: &Seen| s.changed.is_some_and(|at| self.builds - at < KEEPS_CHANGING);
        let is_one = |k: &&String| changed.contains(*k) || self.seen.get(*k).is_some_and(lately);
        now.list.keys().filter(is_one).cloned().collect()
    }

    /// Whether the plugin called `key`, as it is in `some`, ran in the last server that a build made of these
    /// plugins (`line_up`), if any did.
    pub fn ran(&self, line_up: &Digest, some: &Plugins, key: &str) -> Option<bool> {
        let version = some.list[key].digest();
        let run = self.runs.iter().find(|r| r.line_up == *line_up)?;
        (run.plugins.get(key) == Some(&version)).then(|| !run.ran.off.contains(key))
    }

    /// Whom the last start of these plugins, in whichever versions, gave the command that these share to, if they
    /// came to it as they do now. Beside other plugins they may start in another order.
    pub fn gave(&self, now: &Plugins, shared: &Shared) -> Option<&str> {
        self.last_run(now)?.gave(shared)
    }

    /// The commands that the last start of these plugins, in whichever versions, said are shared.
    pub fn shared(&self, now: &Plugins) -> &[Shared] {
        self.last_run(now).map_or(&[], |r| &r.shared)
    }

    /// Whether a start of these plugins, in whichever versions, has shown how they run.
    pub fn has_run(&self, now: &Plugins) -> bool {
        self.last_run(now).is_some()
    }

    fn last_run(&self, now: &Plugins) -> Option<&Ran> {
        let line_up = now.line_up();
        self.runs.iter().find(|r| r.line_up == line_up).map(|r| &r.ran)
    }

    /// Whether the plugin called `key`, as it is in `now`, was off after the last start: that of these plugins,
    /// or of others if there was none of these yet.
    fn is_off(&self, now: &Plugins, key: &str) -> bool {
        let of_others = || {
            let line_ups = self.runs.iter().rev().map(|r| &r.line_up);
            line_ups.into_iter().find_map(|l| self.ran(l, now, key))
        };
        self.ran(&now.line_up(), now, key).or_else(of_others) == Some(false)
    }

    /// The plugins `loaded` of the server `now` didn't do in a base, because of `whose`, if anybody knows.
    /// Else of those that changed since the last build, as the others have done before, or of all if that is
    /// none of them. A start of the server showed which are `off` anyway: that isn't for having come late.
    /// `beside`: the names of others that had a part in it. Without one of them it doesn't hold. Another version of one
    /// may do better, but not if that is no better either.
    /// `is_in_the_log`: all that is wrong is a line that this build looks for.
    #[allow(clippy::too_many_arguments)]
    pub fn failed(
        &mut self,
        now: &Plugins,
        loaded: &BTreeSet<String>,
        whose: Option<&str>,
        beside: &[String],
        why: &str,
        fault: Fault,
        is_in_the_log: bool,
        off: Option<&BTreeSet<String>>,
        t: Timestamp,
    ) {
        let known = whose.map(plugin_key).filter(|k| loaded.contains(k));
        let mut blamed = known.map_or_else(|| self.changed(now), |k| BTreeSet::from([k]));
        blamed.retain(|k| loaded.contains(k));
        if blamed.is_empty() {
            blamed.clone_from(loaded);
        }
        blamed.retain(|k| off.is_none_or(|off| !off.contains(k)));
        for k in blamed {
            let about = self.about(&late(&k), is_in_the_log);
            if self.trouble.get(&about).is_some_and(|u| !u.has_others(now)) {
                self.trouble.remove(&about);
            }
            let before = self.last_time(&about, t);
            let part_of = |o: String| {
                let digest = now.list.get(&o)?.digest();
                let is_first = before.is_none_or(|u| !u.beside.contains_key(&o));
                Some((o, is_first.then_some(digest)))
            };
            let others = beside.iter().map(|name| plugin_key(name)).filter(|o| *o != k);
            let beside: BTreeMap<_, _> = others.filter_map(part_of).collect();
            // What others had a part in before says nothing of its own versions.
            let is_first = before.is_none_or(|u| beside.is_empty() && !u.beside.is_empty());
            let its = Trouble {
                version: (fault == Fault::Failed && is_first).then(|| now.list[&k].digest()),
                beside,
                ..Trouble::new(why)
            };
            self.is_trouble(about, its, t);
        }
    }

    /// The plugins called `off` ran in a server of this one's, and don't in a base without the plugins called
    /// `without`.
    pub fn off(
        &mut self,
        base: &Plugins,
        off: &BTreeSet<String>,
        without: &BTreeSet<String>,
        why: &str,
        t: Timestamp,
    ) {
        for k in off {
            let (key, version) = (in_a_base(k), base.list[k].digest());
            let mut all = without.clone();
            all.extend(
                self.trouble_with(&key, &version, base, t)
                    .into_iter()
                    .flat_map(|u| u.without.clone()),
            );
            let its = Trouble {
                version: Some(version),
                without: all,
                ..Trouble::new(why)
            };
            self.is_trouble(key, its, t);
        }
    }

    /// The base called `id` didn't do, or no other of the recipe `id` would. `is_in_the_log` as for
    /// [`Record::failed`].
    pub fn broken(&mut self, id: &str, why: &str, is_in_the_log: bool, t: Timestamp) {
        self.is_trouble(self.about(id, is_in_the_log), Trouble::new(why), t);
    }

    /// The server takes no plugins once it runs, whichever they are.
    pub fn takes_none(&mut self, why: &str, t: Timestamp) {
        self.is_trouble(SERVER.to_owned(), Trouble::new(why), t);
    }

    /// A player couldn't join the server of a whole build: whatever plugins it is given while it runs, that says
    /// nothing of them. As long as that is known already, another time makes it last no longer.
    pub fn unvisited(&mut self, why: &str, is_costly: bool, t: Timestamp) {
        let its = Trouble {
            is_costly,
            ..Trouble::new(why)
        };
        match self.trouble.get_mut(VISIT).filter(|u| u.holds(t)) {
            Some(u) => {
                *u = Trouble {
                    times: u.times,
                    until: u.until,
                    ..its
                }
            }
            None => self.is_trouble(VISIT.to_owned(), its, t),
        }
    }

    /// One could. In a layered build that says nothing of the server that another recipe's plugins start with.
    pub fn visited(&mut self, is_whole: bool, t: Timestamp) {
        if is_whole || !self.is_unvisited(t) {
            self.trouble.remove(VISIT);
        }
    }

    /// Whether no player could join the server of a whole build a while ago, so that a layered one that has the same
    /// needn't look further.
    pub fn is_unvisited(&self, t: Timestamp) -> bool {
        self.trouble_now(VISIT, t).next().is_some()
    }

    /// Why no player is sent to a server of `r` that is made of a base, nor to that of a base, though its recipe has
    /// it so: because of what that cost a whole build. Not if the recipe asks for it itself. Where the server turns a
    /// player away at once it is tried each time: another recipe's plugins, or their next version, may let it in.
    pub fn no_visit(&self, r: &ResolvedRecipe, t: Timestamp) -> Option<&str> {
        let is_open = r.snapshot.warmup_join && !r.snapshot.warmup_join_required;
        let mut trouble = self.trouble_now(VISIT, t).filter(|u| is_open && u.is_costly);
        trouble.next().map(|u| &*u.why)
    }

    fn about(&self, what: &str, is_in_the_log: bool) -> String {
        let looks_for = self.looks_for.as_ref().filter(|_| is_in_the_log);
        looks_for.map_or(what.to_owned(), |p| in_the_log(what, p))
    }

    /// What `about` had before, if trouble now is one more in a row.
    fn last_time(&self, about: &str, t: Timestamp) -> Option<&Trouble> {
        self.trouble.get(about).filter(|u| u.is_in_a_row(t))
    }

    /// Notes `its` trouble with `about`, for longer each time in a row.
    fn is_trouble(&mut self, about: String, its: Trouble, t: Timestamp) {
        self.trouble.retain(|_, u| u.is_in_a_row(t));
        let times = self.trouble.get(&about).map_or(1, |u| u.times + 1);
        let lasts = FIRST_FOR.saturating_mul(1 << (times - 1).min(10)).min(LONGEST);
        let until = later(t, lasts);
        self.trouble.insert(about, Trouble { times, until, ..its });
    }

    /// The plugins called `loaded` of the server `now` did what they should in a base. That says nothing of what others
    /// had a part in that aren't there, as in another recipe of this server.
    pub fn loaded(&mut self, now: &Plugins, loaded: &BTreeSet<String>) {
        for k in loaded {
            for is_in_the_log in [true, false] {
                let about = self.about(&late(k), is_in_the_log);
                if self.trouble.get(&about).is_some_and(|u| u.has_others(now)) {
                    self.trouble.remove(&about);
                }
            }
        }
    }

    /// A build of `now` has waited for the work of the plugin called `key`, which had come late, in vain (`false`), or
    /// has seen that it ends. What begins again and again has no end either. That holds for this version, and once
    /// another one is like it for all of them: work that is done after a while has to be in the snapshot.
    pub fn work_ends(&mut self, now: &Plugins, key: &str, does: bool, t: Timestamp) {
        let (about, version) = (work(key), now.list[key].digest());
        if does {
            self.trouble.remove(&about);
            return;
        }
        let is_like_another = |u: &Trouble| u.version != Some(version);
        let is_its_nature = self.last_time(&about, t).is_some_and(is_like_another);
        let its = Trouble {
            version: (!is_its_nature).then_some(version),
            ..Trouble::new("its work had no end")
        };
        self.is_trouble(about, its, t);
    }

    /// Whether nobody waits for now for the work of the plugin called `key`, as it is in `now`
    /// ([`Record::work_ends`]).
    pub fn is_endless(&self, now: &Plugins, key: &str, t: Timestamp) -> bool {
        let version = now.list[key].digest();
        self.trouble_with(&work(key), &version, now, t).is_some()
    }

    /// Whether that plugin's work had no end the last time that a build waited for it, in whichever version.
    pub fn was_endless(&self, key: &str) -> bool {
        self.trouble.contains_key(&work(key))
    }

    /// The base of the recipe `hash` with the plugins `base` is there, and they run without those called
    /// `without`.
    pub fn made(&mut self, hash: &str, base: &Plugins, without: &BTreeSet<String>) {
        self.trouble.remove(hash);
        for k in base.list.keys().map(|k| in_a_base(k)) {
            if let Some(u) = self.trouble.get_mut(&k) {
                u.without.retain(|w| !without.contains(w));
                if u.without.is_empty() {
                    self.trouble.remove(&k);
                }
            }
        }
    }

    /// All may be tried again: somebody wants to see it. Which plugins were off stays: it only ever leads to a
    /// start, which looks again.
    pub fn forget_trouble(&mut self) {
        self.trouble.clear();
    }

    /// `now` with what is known of these plugins from before.
    fn told(&self, now: &Plugins, t: Timestamp) -> Plugins {
        let mut told = now.clone();
        for (k, p) in &mut told.list {
            let version = p.digest();
            if let Some(u) = self.trouble_with(&in_a_base(k), &version, now, t) {
                p.needs.clone_from(&u.without);
            }
            if let Some(u) = self.trouble_with(&late(k), &version, now, t) {
                let (name, why) = (&p.info.name, &u.why);
                let why = format!("{name} isn't loaded into a running server for now. The last time: {why}");
                p.stays.get_or_insert(Whole::new(Reason::FailedBefore, why));
            }
        }
        told
    }

    /// Why no build of `now` is layered for now, whatever bases there are.
    pub fn refusal(&self, now: &Plugins, t: Timestamp) -> Option<Whole> {
        if let Some(u) = self.trouble_now(SERVER, t).next() {
            return Some(Whole::new(Reason::ServerType, takes_none(&u.why)));
        }
        let off: BTreeSet<_> = now.list.keys().filter(|k| self.is_off(now, k)).cloned().collect();
        (!off.is_empty()).then(|| {
            let detail = format!(
                "{} was off after the last start, and only another one shows whether it still is",
                now.names(&off).join(", ")
            );
            Whole::new(Reason::PluginOff, detail)
        })
    }

    /// Why `id` is [`Record::broken`], if it is.
    pub fn is_broken(&self, id: &str, t: Timestamp) -> Option<&str> {
        self.trouble_now(id, t).next().map(|u| &*u.why)
    }

    /// Whether `b` can be restored, as far as is known.
    pub fn is_sound(&self, b: &Base, t: Timestamp) -> bool {
        self.is_broken(&b.id, t).is_none() && self.is_broken(&b.recipe_hash.to_string(), t).is_none()
    }

    fn trouble_with(&self, about: &str, version: &Digest, now: &Plugins, t: Timestamp) -> Option<&Trouble> {
        let is_its = |u: &&Trouble| u.version.is_none_or(|v| v == *version) && u.is_beside(now);
        self.trouble_now(about, t).find(is_its)
    }

    /// What didn't work of `about` and isn't tried again yet, for the build that asks.
    fn trouble_now(&self, about: &str, t: Timestamp) -> impl Iterator<Item = &Trouble> {
        let entries = [false, true].map(|is_in_the_log| self.trouble.get(&self.about(about, is_in_the_log)));
        entries.into_iter().flatten().filter(move |u| u.holds(t))
    }
}

impl Trouble {
    /// Whether it isn't tried again yet.
    fn holds(&self, t: Timestamp) -> bool {
        self.until > t && !self.is_ahead(t)
    }

    /// What was seen, of any version and beside any others. [`Record::is_trouble`] knows for how long.
    fn new(why: &str) -> Trouble {
        Trouble {
            why: why.to_owned(),
            version: None,
            without: BTreeSet::new(),
            beside: BTreeMap::new(),
            is_costly: false,
            times: 0,
            until: Timestamp::UNIX_EPOCH,
        }
    }

    /// Whether all that had a part in it are there, in versions that it is about.
    fn is_beside(&self, now: &Plugins) -> bool {
        let is_one = |p: &Plugin, digest: &Option<Digest>| digest.is_none_or(|d| d == p.digest());
        let mut all = self.beside.iter();
        all.all(|(k, digest)| now.list.get(k).is_some_and(|p| is_one(p, digest)))
    }

    /// Whether they are there, in whichever versions.
    fn has_others(&self, now: &Plugins) -> bool {
        self.beside.keys().all(|k| now.list.contains_key(k))
    }

    /// Whether the next time would be one more in a row.
    fn is_in_a_row(&self, t: Timestamp) -> bool {
        later(self.until, LONGEST) > t && !self.is_ahead(t)
    }

    /// Whether it is of a time to come: the clock was ahead, and nobody waits for that.
    fn is_ahead(&self, t: Timestamp) -> bool {
        self.until > later(t, LONGEST)
    }
}

/// What `store` remembers of the server `key`: nothing, if that can't be read. `assets`: the runtime there is
/// now ([`crate::eligibility::HostFacts`]).
pub fn remembered(store: &Store, key: &Digest, assets: &Digest) -> Record {
    let mut record: Record = std::fs::read(store.layers_record(key))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if record.assets.as_ref() != Some(assets) {
        record.assets = Some(*assets);
        record.forget_trouble();
    }
    record
}

/// Changes what `store` remembers of the server `key`. Nothing is flushed: after a power cut there may be
/// less, or nothing that can be read, and a build is whole that need not be.
pub fn remember(
    store: &Store,
    key: &Digest,
    assets: &Digest,
    change: impl FnOnce(&mut Record),
) -> crate::Result<Record> {
    let _up_front = crate::behind::up_front();
    let _alone = crate::fsx::lock_file(&store.layers_lock(key))?;
    let mut record = remembered(store, key, assets);
    change(&mut record);
    crate::fsx::write_json_volatile(&store.layers_record(key), &record, 0o644)?;
    Ok(record)
}

fn later(now: Timestamp, by: SignedDuration) -> Timestamp {
    now.checked_add(by).unwrap_or(Timestamp::MAX)
}

/// A base and what to load into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layer {
    pub base: Base,
    /// The late plugins' [`plugin_key`]s: none, when the recipe only lost some.
    pub late: BTreeSet<String>,
}

/// How to build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub how: Result<Layer, Whole>,
    /// The plugins that a base for the next builds would leave out, if they are worth one that isn't
    /// there.
    pub wanted: Option<BTreeSet<String>>,
}

/// How to build a server with the plugins `now`, given what is remembered of it and its bases.
pub fn choose(now: &Plugins, record: &Record, bases: &[Base], t: Timestamp) -> Choice {
    let best_for = |now: &Plugins| {
        bases
            .iter()
            .filter(|b| record.is_sound(b, t))
            .filter_map(|b| Some((b, now.late_on(&b.plugins)?)))
            .filter(|(_, late)| now.fit_one_request(late))
            .min_by_key(|(_, late)| late.len())
    };
    if let Some(why) = record.refusal(now, t) {
        return Choice {
            how: Err(why),
            wanted: None,
        };
    }
    let untold = now;
    let now = &record.told(now, t);
    let best = best_for(now);

    let changed = record.changed(now);
    let rest_changed = changed.iter().any(|c| now.rest.contains_key(c));
    let changed: BTreeSet<_> = changed.into_iter().filter(|c| now.list.contains_key(c)).collect();
    let (stay, may_be_late): (BTreeSet<_>, _) = record
        .keep_changing(now, &changed)
        .into_iter()
        .partition(|k| now.stays(k).is_some());
    let late = now.with_dependents(may_be_late);
    // What stays has to be in the base, so there is no point in one while that is changing.
    let is_settled = !rest_changed && changed.iter().all(|k| late.contains(k));
    let for_nothing = best.as_ref().map(|(_, l)| l.difference(&late).count());
    let is_better = for_nothing.is_none_or(|n| n >= TOO_MANY);
    let fits = now.fit_one_request(&late);
    let wanted = (is_settled && is_better && fits && !late.is_empty()).then(|| late.clone());

    let how = match best {
        Some((base, late)) => Ok(Layer {
            base: base.clone(),
            late,
        }),
        None if !fits => Err(Whole::new(
            Reason::TooBig,
            format!(
                "{} are too much for a running server",
                now.names(&late).join(", ")
            ),
        )),
        None => {
            // One that would do if it weren't for those that failed.
            let failed = best_for(untold).and_then(|(_, late)| late.iter().find_map(|k| now.stays(k)));
            let why = || no_base(now, record, &changed, &stay, rest_changed, wanted.as_ref());
            Err(failed.unwrap_or_else(why))
        }
    };
    Choice { how, wanted }
}

/// Why there is no base for `now`.
fn no_base(
    now: &Plugins,
    record: &Record,
    changed: &BTreeSet<String>,
    stay: &BTreeSet<String>,
    rest_changed: bool,
    wanted: Option<&BTreeSet<String>>,
) -> Whole {
    if record.builds == 0 {
        return Whole::new(Reason::FirstBuild, "nothing is known of this server yet");
    }
    if let Some(why) = changed.intersection(stay).find_map(|k| now.stays(k)) {
        return why;
    }
    if rest_changed {
        return Whole::new(
            Reason::PluginFiles,
            "a file in plugins/ changed that belongs to no plugin",
        );
    }
    Whole::new(
        Reason::NoBase,
        match wanted {
            Some(late) => format!("there is no snapshot without {} yet", now.names(late).join(", ")),
            None => "no snapshot that a build could start from has the plugins of this server".to_owned(),
        },
    )
}

#[cfg(test)]
pub(crate) mod tests;
