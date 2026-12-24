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
//! - Whoever loads after a late plugin is late too, whether it needs it (`depend`) or only goes after it
//!   (`softdepend`, `loadbefore`): the others found their server as a start gives it.
//! - Some plugins only a starting server can load, and some may want a network that only a bake has
//!   ([`Plugin::stays`]). They belong in the base, with whatever they load after.
//! - So do those that didn't load ([`Record::failed`]). Nobody says which one of several it was, but those
//!   that hadn't changed have loaded before.
//!
//! Which base is made ([`Choice::wanted`]) follows from what a store remembers of a server
//! ([`Record`]): one without the plugins that changed in the last [`KEEPS_CHANGING`] builds. The first
//! build of a server has nothing to go by, so a server that is built once never gets one.

use crate::digest::{Digest, Sha256Hex};
use crate::jar::{PluginInfo, plugin_key};
use crate::manifest::Manifest;
use crate::recipe::{Egress, ReadyCondition};
use crate::resolved::ResolvedRecipe;
use crate::store::Store;
use jiff::{SignedDuration, Timestamp};
use propel_proto::api::Layering;
use propel_proto::plugins::{self, MAX_BYTES, MAX_FILES};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// For how many builds a plugin that changed is left out of a base.
pub const KEEPS_CHANGING: u64 = 5;
/// How long plugins that failed to load are not tried again. A refusal is for good, a failure may have
/// been an outage's.
pub const FAILED_FOR: SignedDuration = SignedDuration::from_hours(1);
/// How many bases a store keeps, of whichever servers.
pub const MAX_BASES: usize = 2;
/// How long a base is kept that no build uses: a weekend.
const BASE_UNUSED_FOR: SignedDuration = SignedDuration::from_hours(72);
/// How long is remembered what a server's builds were like.
pub const RECORD_KEPT: std::time::Duration = std::time::Duration::from_secs(30 * 86_400);
/// Files outside `plugins/` that a server reads once, when all its plugins run.
const READ_AFTER_PLUGINS: [&str; 2] = ["permissions.yml", "help.yml"];

/// [`Whole::reason`] where only a base is missing.
pub const NO_BASE: &str = "no_base";

/// The key in a manifest's `extra` that marks a base; its value names the plugins it is without.
pub const BASE_WITHOUT: &str = "base_without";
/// The key there of how a build made the snapshot ([`Layering`]).
pub const LAYERING: &str = "layering";

/// Whether `m` is a base: Propel's own, made for the next builds and removed when they don't need it.
pub fn is_base(m: &Manifest) -> bool {
    m.extra.contains_key(BASE_WITHOUT)
}

/// The plugins that `m` is without, if it is a base.
pub fn base_without(m: &Manifest) -> Option<Vec<String>> {
    serde_json::from_value(m.extra.get(BASE_WITHOUT)?.clone()).ok()
}

/// How a build made `m`, if that says so.
pub fn layering(m: &Manifest) -> Option<Layering> {
    serde_json::from_value(m.extra.get(LAYERING)?.clone()).ok()
}

/// Whether some of its plugins were loaded late.
pub fn is_layered(m: &Manifest) -> bool {
    layering(m).is_some_and(|l| l.used)
}

/// Why a build is whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Whole {
    /// A word for programs ([`Layering::reason`]).
    pub reason: &'static str,
    /// A sentence for people.
    pub detail: String,
}

impl Whole {
    pub fn new(reason: &'static str, detail: impl Into<String>) -> Whole {
        Whole {
            reason,
            detail: detail.into(),
        }
    }

    pub fn layering(&self) -> Layering {
        Layering {
            reason: Some(self.reason.into()),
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
            if name
                .split('/')
                .next()
                .is_some_and(|d| d.eq_ignore_ascii_case("update"))
            {
                return Err(Whole::new(
                    "update_folder",
                    format!("only a starting server takes {}", a.dest),
                ));
            }
            if !a.is_plugin_jar() {
                rest.insert(a.dest.clone(), a.sha256);
                continue;
            }
            let info = jars
                .info(&a.sha256)
                .map_err(|e| Whole::new("unclear_plugin", format!("{name}: {e}")))?;
            let key = plugin_key(&info.name);
            let plugin = Plugin {
                info,
                files: BTreeMap::from([(a.dest.clone(), a.sha256)]),
                bytes: 0,
                stays: None,
            };
            if list.insert(key, plugin).is_some() {
                return Err(Whole::new("unclear_plugin", format!("{name} is there twice")));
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

    /// The files of the plugins called `keys`, by where they go.
    pub fn files(&self, keys: &BTreeSet<String>) -> BTreeMap<String, Sha256Hex> {
        keys.iter()
            .flat_map(|k| &self.list[k].files)
            .map(|(dest, sha)| (dest.clone(), *sha))
            .collect()
    }

    /// `some`, and whoever loads after one of these.
    fn with_dependents(&self, mut some: BTreeSet<String>) -> BTreeSet<String> {
        loop {
            let more: Vec<_> = self
                .list
                .iter()
                .filter(|(k, p)| !some.contains(*k) && some.iter().any(|s| self.list[s].goes_before(p)))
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
        let late = self.with_dependents(BTreeSet::from([key.to_owned()]));
        // Its own reason first.
        let first = std::iter::once(key).chain(late.iter().map(String::as_str));
        first.into_iter().find_map(|k| self.list[k].stays.clone())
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
        return Some(Whole::new("needs_start", format!("{name}: {why}")));
    }
    // A bake has egress for the plugins' first start, a snapshot's VM only what the recipe gives.
    let has_bake = r.snapshot.bake != Some(false) && r.network.egress != Egress::Nat;
    let may_download = p.info.has_libraries
        || p.files
            .iter()
            .any(|(d, s)| plugins::is_jar(d) && jars.is_from_afar(s));
    if has_bake && may_download {
        return Some(Whole::new(
            "needs_bake",
            format!("{name} may download what it needs on its first start, which only a bake lets it"),
        ));
    }
    if let Some(why) = p.files.keys().find_map(|d| plugins::dest_problem(d)) {
        return Some(Whole::new("needs_start", format!("{name}: {why}")));
    }
    (p.bytes > MAX_BYTES || p.files.len() > MAX_FILES).then(|| {
        Whole::new(
            "too_big",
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
            "server_type",
            format!("a running {} server takes no plugins", kind.title()),
        ));
    }
    if r.snapshot.bake == Some(true) {
        return Some(Whole::new(
            "needs_bake",
            "snapshot.bake asks for a start of its own",
        ));
    }
    if matches!(r.snapshot.ready, ReadyCondition::Log(_)) {
        return Some(Whole::new(
            "ready_log",
            "snapshot.ready waits for a line that only a start may log",
        ));
    }
    if let Some(a) = r.java.args.iter().find(|a| a.contains(plugins::DIR)) {
        return Some(Whole::new(
            "java_args",
            format!("java.args names a file in plugins/: {a}"),
        ));
    }
    let is_read_after = |dest: &str| READ_AFTER_PLUGINS.contains(&dest);
    let file = r.artifacts.iter().map(|a| &a.dest).find(|d| is_read_after(d));
    file.map(|file| {
        Whole::new(
            "server_files",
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
    /// Whose it is ([`server_key`]), if a build can use it at all.
    server: Option<Digest>,
    made: Timestamp,
    used: Timestamp,
}

/// Of the bases among `snapshots`, those that `store` keeps for nothing, and why. `usable`: whether a build
/// could restore it here. `short`: the disk is nearly full.
pub fn surplus(
    store: &Store,
    snapshots: &[Manifest],
    usable: &dyn Fn(&Manifest) -> bool,
    now: Timestamp,
    short: bool,
) -> BTreeMap<String, &'static str> {
    let server = |m: &Manifest| {
        let r = crate::build::recorded_recipe(store, &m.fingerprint.recipe_hash).ok()?;
        usable(m).then(|| server_key(&r))
    };
    let kept = |m: &Manifest| Kept {
        id: m.id.clone(),
        server: server(m),
        made: m.created_at,
        used: crate::snapshots::last_used(store, m),
    };
    let bases = snapshots.iter().filter(|m| is_base(m)).map(kept).collect();
    surplus_of(bases, now, short)
}

fn surplus_of(mut bases: Vec<Kept>, now: Timestamp, short: bool) -> BTreeMap<String, &'static str> {
    // One that was just made was never used, and its server's older one a moment ago.
    bases.sort_by_key(|b| std::cmp::Reverse(b.made));
    let mut servers = BTreeSet::new();
    let mut gone = BTreeMap::new();
    let mut kept = Vec::new();
    for b in bases {
        let why = match b.server {
            None => Some("no build can use it"),
            Some(s) if !servers.insert(s) => Some("its server has a newer one"),
            _ if now.duration_since(b.used) > BASE_UNUSED_FOR => Some("no build used it for days"),
            _ if short => Some("the disk is nearly full"),
            _ => None,
        };
        match why {
            Some(why) => drop(gone.insert(b.id, why)),
            None => kept.push(b),
        }
    }
    kept.sort_by_key(|b| std::cmp::Reverse(b.used));
    let rest = kept.into_iter().skip(MAX_BASES);
    gone.extend(rest.map(|b| (b.id, "other servers' bases were used since")));
    gone
}

/// What a store remembers of a server ([`server_key`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// How often it was built.
    pub builds: u64,
    /// The plugins of the last build.
    plugins: BTreeMap<String, Seen>,
    /// The digest of [`Plugins::rest`] then.
    rest: Option<Digest>,
    /// What isn't tried again: a plugin by its [`Plugin::digest`], a base by its id, or by its recipe's hash
    /// if there is none.
    unfit: BTreeMap<String, Unfit>,
    /// [`Record::image_mark`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_mark: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    digest: Digest,
    /// The last build that it was new or another one in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changed: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Unfit {
    why: String,
    /// For good without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<Timestamp>,
}

impl Record {
    /// What the server images of this server's bases are named by, besides their recipe: `new`, the first
    /// time. No other store has it. The snapshots made of a base go to other stores with its image, under
    /// its name, and a bake of the same recipe there is never the same file.
    pub fn image_mark(&mut self, new: impl FnOnce() -> String) -> String {
        self.image_mark.get_or_insert_with(new).clone()
    }

    /// A build of the server with these plugins has succeeded.
    pub fn built(&mut self, now: &Plugins) {
        self.builds += 1;
        let changed = self.changed(now);
        let seen = |(key, p): (&String, &Plugin)| {
            let before = self.plugins.get(key).and_then(|s| s.changed);
            let seen = Seen {
                digest: p.digest(),
                changed: changed.contains(key).then_some(self.builds).or(before),
            };
            (key.clone(), seen)
        };
        self.plugins = now.list.iter().map(seen).collect();
        self.rest = Some(digest(&now.rest));
    }

    /// The plugins that are new or others than in the last build: none if this is the first.
    fn changed(&self, now: &Plugins) -> BTreeSet<String> {
        let is_same =
            |(k, p): &(&String, &Plugin)| self.plugins.get(*k).is_some_and(|s| s.digest == p.digest());
        match self.rest {
            None => BTreeSet::new(),
            Some(_) => now
                .list
                .iter()
                .filter(|kp| !is_same(kp))
                .map(|(k, _)| k.clone())
                .collect(),
        }
    }

    /// Those that keep changing, as far as that shows.
    fn keep_changing(&self, now: &Plugins) -> BTreeSet<String> {
        let lately = |s: &Seen| s.changed.is_some_and(|at| self.builds - at < KEEPS_CHANGING);
        let mut some = self.changed(now);
        some.extend(
            now.list
                .keys()
                .filter(|k| self.plugins.get(*k).is_some_and(lately))
                .cloned(),
        );
        some
    }

    /// These plugins of the server `now` didn't load into a base. Those that changed since the last build
    /// aren't tried again as they are, or all if that is none of them. `refused`: no server will ever take
    /// them.
    pub fn failed(&mut self, now: &Plugins, late: &BTreeSet<String>, why: &str, refused: bool, t: Timestamp) {
        self.forget_old(t);
        let mut blamed = self.changed(now);
        blamed.retain(|k| late.contains(k));
        for k in if blamed.is_empty() { late } else { &blamed } {
            let unfit = Unfit {
                why: why.to_owned(),
                until: (!refused).then(|| later(t)),
            };
            self.unfit.insert(now.list[k].digest().to_string(), unfit);
        }
    }

    /// `now`, where those that [`Record::failed`] stay in the base.
    fn told(&self, now: &Plugins, t: Timestamp) -> Plugins {
        let mut told = now.clone();
        for p in told.list.values_mut().filter(|p| p.stays.is_none()) {
            p.stays = self.unfit(&p.digest().to_string(), t).map(|u| {
                let detail = format!(
                    "{} didn't load into a running server before: {}",
                    p.info.name, u.why
                );
                Whole::new("failed_before", detail)
            });
        }
        told
    }

    /// The base called `id` couldn't be restored, or the one of the recipe `id` not be made.
    pub fn broken(&mut self, id: &str, why: String, now: Timestamp) {
        self.forget_old(now);
        let until = Some(later(now));
        self.unfit.insert(id.to_owned(), Unfit { why, until });
    }

    /// Whether `id` is [`Record::broken`].
    pub fn is_broken(&self, id: &str, now: Timestamp) -> bool {
        self.unfit(id, now).is_some()
    }

    fn forget_old(&mut self, now: Timestamp) {
        self.unfit.retain(|_, u| u.until.is_none_or(|t| t > now));
    }

    fn unfit(&self, key: &str, now: Timestamp) -> Option<&Unfit> {
        self.unfit.get(key).filter(|u| u.until.is_none_or(|t| t > now))
    }
}

/// What `store` remembers of the server `key`: nothing, if that can't be read.
pub fn remembered(store: &Store, key: &Digest) -> Record {
    std::fs::read(store.layers_record(key))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Changes what `store` remembers of the server `key`. Nothing is flushed: after a power cut there may be
/// less, or nothing that can be read, and a build is whole that need not be.
pub fn remember(store: &Store, key: &Digest, change: impl FnOnce(&mut Record)) -> crate::Result<Record> {
    let _alone = crate::fsx::lock_file(&store.layers_lock(key))?;
    let mut record = remembered(store, key);
    change(&mut record);
    crate::fsx::write_json_volatile(&store.layers_record(key), &record, 0o644)?;
    Ok(record)
}

fn later(now: Timestamp) -> Timestamp {
    now.checked_add(FAILED_FOR).unwrap_or(Timestamp::MAX)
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
            .filter(|b| !record.is_broken(&b.id, t))
            .filter_map(|b| Some((b, now.late_on(&b.plugins)?)))
            .filter(|(_, late)| now.fit_one_request(late))
            .min_by_key(|(_, late)| late.len())
    };
    let untold = now;
    let now = &record.told(now, t);
    let best = best_for(now);

    let changed = record.changed(now);
    let (stay, may_be_late): (BTreeSet<_>, _) = record
        .keep_changing(now)
        .into_iter()
        .partition(|k| now.stays(k).is_some());
    let late = now.with_dependents(may_be_late);
    let rest_changed = record.rest.is_some_and(|d| d != digest(&now.rest));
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
            "too_big",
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
        return Whole::new("first_build", "nothing is known of this server yet");
    }
    if let Some(why) = changed.intersection(stay).find_map(|k| now.stays(k)) {
        return why;
    }
    if rest_changed {
        return Whole::new(
            "plugin_files",
            "a file in plugins/ changed that belongs to no plugin",
        );
    }
    Whole::new(
        NO_BASE,
        match wanted {
            Some(late) => format!("there is no base without {} yet", now.names(late).join(", ")),
            None => "no base has the plugins that this server has now".to_owned(),
        },
    )
}

#[cfg(test)]
mod tests;
