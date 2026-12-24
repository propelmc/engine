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
//! - So does one that is off after a start too: it is off in the base as well, and nothing is lost.
//! - And so, for a while, does one that didn't do when it was loaded late ([`Record::failed`]).
//!
//! What a store remembers of a server ([`Record`]) is what its builds have shown, whichever recipes and
//! branches of it they were of: which version of each plugin was the last, whether that ran, and what didn't
//! work. Of the last nothing is for good: it is tried again, after an hour, after two if it fails again, and
//! so on, each day at the latest. Once it works, that is forgotten.
//!
//! Which base is made ([`Choice::wanted`]) follows from that: one without the plugins that changed in the last
//! [`KEEPS_CHANGING`] builds. The first build of a server has nothing to go by, so a server that is built once
//! never gets one.

use crate::digest::{Digest, Sha256Hex};
use crate::jar::uses::Uses;
use crate::jar::{PluginInfo, plugin_key};
use crate::manifest::Manifest;
use crate::recipe::ReadyCondition;
use crate::resolved::ResolvedRecipe;
use crate::store::Store;
use jiff::{SignedDuration, Timestamp};
use propel_proto::api::Layering;
use propel_proto::plugins::{self, LoadedPlugin, MAX_BYTES, MAX_FILES};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// For how many builds a plugin that changed is left out of a base.
pub const KEEPS_CHANGING: u64 = 5;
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

/// The key in a manifest's `extra` that marks a base; its value names the plugins it is without.
pub const BASE_WITHOUT: &str = "base_without";
/// The key there of the plugins that a base has. Another one with the same plugins, and without the same, takes
/// its place.
pub const BASE_WITH: &str = "base_with";
/// The key there of how a build made the snapshot ([`Layering`]).
pub const LAYERING: &str = "layering";

/// Whether `m` is a base: Propel's own, made for the next builds and removed when they don't need it.
pub fn is_base(m: &Manifest) -> bool {
    m.extra.contains_key(BASE_WITHOUT)
}

/// The plugins that `m` is without, if it is a base.
pub fn base_without(m: &Manifest) -> Option<Vec<String>> {
    names_in(m, BASE_WITHOUT)
}

fn names_in(m: &Manifest, mark: &str) -> Option<Vec<String>> {
    serde_json::from_value(m.extra.get(mark)?.clone()).ok()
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
    pub const ALL: [Reason; 21] = [
        Reason::FirstBuild,
        Reason::NoBase,
        Reason::BaseNotMade,
        Reason::NoRoom,
        Reason::NeedsStart,
        Reason::NeedsBake,
        Reason::LoadFailed,
        Reason::Refused,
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

    pub fn layering(&self) -> Layering {
        Layering {
            reason: Some(self.reason.as_str().into()),
            detail: Some(self.detail.clone()),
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
            self.uses.asks_for(&other.info).then_some("its code asks for")
        }
    }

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
    /// Which plugins its code asks for: none, where that can't be read.
    fn uses(&self, jar: &Sha256Hex) -> Uses;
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
            let info = jars
                .info(&a.sha256)
                .map_err(|e| Whole::new(Reason::UnclearPlugin, format!("{name}: {e}")))?;
            let key = plugin_key(&info.name);
            let plugin = Plugin {
                info,
                files: BTreeMap::from([(a.dest.clone(), a.sha256)]),
                bytes: 0,
                stays: None,
                uses: jars.uses(&a.sha256),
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

    /// Of the plugins called `late`, those whose code asks for one that isn't, though neither says so, and
    /// what that means, in a sentence each. They find it running, always.
    pub fn undeclared(&self, late: &BTreeSet<String>) -> Vec<String> {
        let earlier = || {
            self.list
                .iter()
                .filter(|(k, _)| !late.contains(*k))
                .map(|(_, p)| p)
        };
        let asks = |p: &Plugin, e: &Plugin| p.uses.asks_for(&e.info) && !e.goes_before(p);
        late.iter()
            .map(|k| &self.list[k])
            .flat_map(|p| earlier().filter(move |e| asks(p, e)).map(move |e| (p, e)))
            .map(|(p, e)| {
                let (p, e) = (&p.info.name, &e.info.name);
                format!("{p} uses {e}, which its plugin.yml doesn't name: at a start {p} may come first")
            })
            .collect()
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

/// The recipe of a base for `r` without the plugins that `late` are the files of. Its warmup lines may
/// be a late plugin's commands: whoever gives it its plugins sends them then.
pub fn base_recipe(r: &ResolvedRecipe, late: &BTreeMap<String, Sha256Hex>) -> ResolvedRecipe {
    let mut base = r.clone();
    base.artifacts.retain(|a| !late.contains_key(&a.dest));
    base.snapshot.warmup.clear();
    base
}

/// What bases and records go by: `r` but for its plugins and its warmup lines.
pub fn server_key(r: &ResolvedRecipe) -> Digest {
    base_recipe(&r.without_plugins(), &BTreeMap::new()).recipe_hash()
}

/// A base in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    /// The snapshot's.
    pub id: String,
    pub recipe_hash: Digest,
    pub plugins: Plugins,
}

/// A base as to whether it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    id: String,
    /// The digest of whose it is ([`server_key`]) and of the names of the plugins that it is with and without,
    /// if a build can use it at all.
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
    let of = |m: &Manifest| {
        let r = crate::build::recorded_recipe(store, &m.fingerprint.recipe_hash).ok()?;
        usable(m).then(|| digest(&(server_key(&r), names_in(m, BASE_WITH), names_in(m, BASE_WITHOUT))))
    };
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
    /// What didn't work, by what it is about: a plugin loaded late ([`late`]) or in a base without another
    /// ([`in_a_base`]), or a base, by its id or its recipe's hash.
    trouble: BTreeMap<String, Trouble>,
    /// The runtime that it didn't work with: another one may do better.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assets: Option<Digest>,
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
    /// Whether this version ran in the last server that a build made of each [`Plugins::line_up`]: beside
    /// other plugins it may do otherwise.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ran: BTreeMap<Digest, bool>,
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

/// What [`Record::trouble`] has of the plugin called `key`, as it was loaded late. No key has a space.
fn late(key: &str) -> String {
    format!("late {key}")
}

/// What it has of that plugin in a base without others.
fn in_a_base(key: &str) -> String {
    format!("base {key}")
}

impl Record {
    /// A build of the server with these plugins has succeeded. `off`: those that didn't run in it, if anybody
    /// has looked.
    pub fn built(&mut self, now: &Plugins, off: Option<&BTreeSet<String>>, t: Timestamp) {
        let (changed, line_up) = (self.changed(now), now.line_up());
        self.builds += 1;
        for (what, digest) in now.digests() {
            let before = self.seen.get(what);
            let same = before.filter(|s| s.digest == digest);
            let mut ran = same.map(|s| s.ran.clone()).unwrap_or_default();
            if let Some(off) = off.filter(|_| now.list.contains_key(what)) {
                ran.insert(line_up, !off.contains(what));
            }
            let seen = Seen {
                digest,
                changed: changed
                    .contains(what)
                    .then_some(self.builds)
                    .or(before.and_then(|s| s.changed)),
                build: self.builds,
                at: t,
                ran,
            };
            self.seen.insert(what.to_owned(), seen);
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
        let seen = self.seen.get(key).filter(|s| s.digest == version)?;
        seen.ran.get(line_up).copied()
    }

    /// The plugins `loaded` of the server `now` didn't do in a base, because of `whose`, if anybody knows.
    /// Else of those that changed since the last build, as the others have done before, or of all if that is
    /// none of them. A start of the server showed which are `off` anyway: that isn't for having come late.
    #[allow(clippy::too_many_arguments)]
    pub fn failed(
        &mut self,
        now: &Plugins,
        loaded: &BTreeSet<String>,
        whose: Option<&str>,
        why: &str,
        fault: Fault,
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
            let is_first = !self.trouble.contains_key(&late(&k));
            let version = (fault == Fault::Failed && is_first).then(|| now.list[&k].digest());
            self.is_trouble(late(&k), version, why, BTreeSet::new(), t);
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
                self.trouble_with(&key, &version, t)
                    .into_iter()
                    .flat_map(|u| u.without.clone()),
            );
            self.is_trouble(key, Some(version), why, all, t);
        }
    }

    /// The base called `id` didn't do, or no other of the recipe `id` would.
    pub fn broken(&mut self, id: &str, why: &str, t: Timestamp) {
        self.is_trouble(id.to_owned(), None, why, BTreeSet::new(), t);
    }

    fn is_trouble(
        &mut self,
        about: String,
        version: Option<Digest>,
        why: &str,
        without: BTreeSet<String>,
        t: Timestamp,
    ) {
        // For as long as the next time would still be one more in a row.
        self.trouble.retain(|_, u| later(u.until, LONGEST) > t);
        let times = self.trouble.get(&about).map_or(1, |u| u.times + 1);
        let lasts = FIRST_FOR.saturating_mul(1 << (times - 1).min(10)).min(LONGEST);
        let trouble = Trouble {
            why: why.to_owned(),
            version,
            without,
            times,
            until: later(t, lasts),
        };
        self.trouble.insert(about, trouble);
    }

    /// The plugins called `loaded` did what they should in a base.
    pub fn loaded(&mut self, loaded: &BTreeSet<String>) {
        for k in loaded {
            self.trouble.remove(&late(k));
        }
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

    /// All may be tried again: somebody wants to see it.
    pub fn forget_trouble(&mut self) {
        self.trouble.clear();
    }

    /// `now` with what is known of these plugins from before.
    fn told(&self, now: &Plugins, t: Timestamp) -> Plugins {
        let (mut told, line_up) = (now.clone(), now.line_up());
        for (k, p) in &mut told.list {
            let version = p.digest();
            if let Some(u) = self.trouble_with(&in_a_base(k), &version, t) {
                p.needs.clone_from(&u.without);
            }
            let name = &p.info.name;
            let why = if let Some(u) = self.trouble_with(&late(k), &version, t) {
                format!(
                    "{name} isn't loaded into a running server for now. The last time: {}",
                    u.why
                )
            } else if self.ran(&line_up, now, k) == Some(false) {
                format!("{name} was off in the last build's server, and so isn't loaded into a running one")
            } else {
                continue;
            };
            p.stays.get_or_insert(Whole::new(Reason::FailedBefore, why));
        }
        told
    }

    /// Why `id` is [`Record::broken`], if it is.
    pub fn is_broken(&self, id: &str, t: Timestamp) -> Option<&str> {
        self.trouble.get(id).filter(|u| u.until > t).map(|u| &*u.why)
    }

    /// Whether `b` can be restored, as far as is known.
    pub fn is_sound(&self, b: &Base, t: Timestamp) -> bool {
        self.is_broken(&b.id, t).is_none() && self.is_broken(&b.recipe_hash.to_string(), t).is_none()
    }

    fn trouble_with(&self, about: &str, version: &Digest, t: Timestamp) -> Option<&Trouble> {
        let u = self.trouble.get(about).filter(|u| u.until > t)?;
        u.version.is_none_or(|v| v == *version).then_some(u)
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
    let is_better = best.as_ref().is_none_or(|(_, l)| !l.is_subset(&late));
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
            Some(late) => format!("there is no base without {} yet", now.names(late).join(", ")),
            None => "no base has the plugins that this server has now".to_owned(),
        },
    )
}

#[cfg(test)]
mod tests;
