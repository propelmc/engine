//! A snapshot made of a base: restored, given the plugins that changed, and made a snapshot again. Which
//! plugins those are, and which base there is for them, is [`crate::layers`]' to say.
//!
//! - **The snapshot is the one that a whole build would have made, or the build goes whole and says why.**
//!   So the late plugins go through all that they would there: the recipe's warmup, a player's visit, the
//!   ticks and the save after it, and the settle ([`Builder::warm`]). After that the server is looked at. The
//!   agent in it says what it saw ([`late_plugins::Loaded`]); that a plugin wanted a network, which only a
//!   bake would have given it, is in the log ([`misses_network`]); and no plugin may be off that a start has
//!   running. Nor may one in a base ([`Builder::make_base`]). Which are off after a start, each whole build
//!   asks its server ([`Builder::see_who_is_off`]).
//! - **No build is lost to this, and none is slower for its want of a base.** Whatever goes wrong here,
//!   the build goes on whole and its result is that one's, an error too. The exceptions are a cancel, and
//!   a want of room: a whole build needs as much. A base is made afterwards ([`Builder::make_base`]), when
//!   the caller has their snapshot.
//! - **What is there is the recipe's**: its fingerprint, its recorded recipe, its warmup lines and settle
//!   after the plugins came. Only the server image is the base's, as the guest has it open: whoever wants a
//!   server directory with every plugin makes the recipe's own ([`Builder::own_image`]).
//! - What failed is remembered once the whole build has succeeded, so it isn't tried in every build. Whose
//!   fault it was ([`Of`]) says what isn't tried again: nothing at all, if it was the host's
//!   ([`is_the_hosts`]), nor what a whole build had wrong as well; that base alone, if its memory can't be
//!   read any more ([`crate::vm::RunningVm::lost`]). `--force` forgets it.

use super::{
    BakedImage, Builder, Effective, ImageKind, ImageMeta, Keep, SNAPSHOT_VM, Subject, fingerprint, ms_since,
};
use crate::boot;
use crate::digest::{Digest, Sha256Hex};
use crate::fsx::RemoveOnDrop;
use crate::jar::uses::Uses;
use crate::jar::{PluginInfo, plugin_key};
use crate::late_plugins::{self, PluginFile};
use crate::layers::{self, Base, Fault, Layer, Plugins, Reason, Record, Whole};
use crate::lock::{Lock, LockedPlugin};
use crate::manifest::{Fingerprint, Manifest, SnapshotState};
use crate::resolved::ResolvedRecipe;
use crate::snapshots::{self, DiskReport};
use crate::store::{self, Store};
use crate::vm::{CloneMemory, CloneSpec};
use crate::vsock::Control;
use crate::{PropelError, Result};
use jiff::Timestamp;
use propel_proto::ErrorCode;
use propel_proto::api::{BuildPhase, DEFAULT_LOAD_PLUGINS_TIMEOUT_MS, Layering};
use propel_proto::control::LogLine;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// How long the plugins may take to load.
const PLUGINS_TIMEOUT: Duration = Duration::from_millis(DEFAULT_LOAD_PLUGINS_TIMEOUT_MS);
/// From the base's clock step to its server's answer. It takes some ms, or something is wrong.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// What a server without a network logs, at whatever level, when a plugin looks for one.
static OFFLINE: LazyLock<regex::RegexSet> = LazyLock::new(|| {
    regex::RegexSet::new([
        r"\b(UnknownHost|NoRouteToHost|(Http)?(Host)?Connect(Timeout)?|SocketTimeout|HttpTimeout|UnresolvedAddress)Exception\b",
        r"Network is unreachable|Temporary failure in name resolution",
    ])
    .expect("constant patterns")
});

/// Whom the server itself asks, again and again while it finds no network: Mojang's list of services, and
/// whether there is a newer build of it.
static SERVERS_OWN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\b(discovery\.minecraftservices\.com|(fill|api)\.papermc\.io|api\.purpurmc\.org)\b")
        .expect("a constant pattern")
});

/// Whether a plugin looked for a network, says this line of the log.
fn misses_network(line: &str) -> bool {
    OFFLINE.is_match(line) && !SERVERS_OWN.is_match(line)
}

/// What a layered build restores a base from ([`Builder::clones`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneFrom {
    /// Its hot file, on a disk (macOS).
    Hot,
    /// Its disk tier, page by page (Linux): the VM's RAM is its own then, as that of one that boots. So a
    /// build needs the same room either way, and a base needs none while it isn't used.
    Chunks,
}

/// Who makes bases in the background.
pub trait Bases {
    /// A build is about to need the machine: the base that is being made is given up or, if it would serve
    /// that build (`fits`) and is well under way, waited for (`true`), which `waits` hears first.
    fn make_way(&self, fits: &dyn Fn(&WantedBase) -> bool, waits: &mut dyn FnMut()) -> bool;

    /// Why none of a server with `mem` bytes of memory is made now, if the host is too full for it.
    fn no_room(&self, mem: u64) -> Option<&'static str>;
}

/// A base that is worth making ([`Wish::base`]).
#[derive(Debug, Clone, PartialEq)]
pub struct WantedBase {
    pub recipe: ResolvedRecipe,
    /// The names of the plugins that it is without.
    pub without: Vec<String>,
    /// Those that it has.
    plugins: Plugins,
    /// Of the recipe that it is for ([`Plugins::line_up`]).
    line_up: Digest,
    lock: Lock,
    /// Whose it is ([`layers::server_key`]).
    pub server: Digest,
}

/// What a build has to say of the bases of its server.
#[derive(Debug, Clone, PartialEq)]
pub struct Wish {
    /// The one that would make the next build quicker.
    pub base: Option<WantedBase>,
    server: Digest,
    plugins: Plugins,
}

impl Wish {
    /// Whether nobody needs `earlier` any more, which a build before this one wanted: its recipe wants another
    /// one now or none, or no build will have those very plugins again.
    pub fn is_instead_of(&self, earlier: &WantedBase) -> bool {
        self.server == earlier.server
            && (self.plugins.line_up() == earlier.line_up || earlier.plugins.is_outdated_by(&self.plugins))
    }
}

/// What a base got.
pub(super) struct Loaded {
    layering: Layering,
    /// Where the server's log stood before. `None`: it got nothing.
    pub(super) log_offset: Option<u64>,
    /// When the last of them had been enabled.
    enabled: Instant,
}

/// How long a server runs with a late plugin at least, before the snapshot: as long as one that no player
/// visits settles after its start ([`crate::recipe`]). What a plugin has put off until a moment later, and
/// what it asked of a network or a database, is done by then or is in the log.
const RUNS_FOR: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 3_000 });

impl Loaded {
    /// What is left of [`RUNS_FOR`].
    pub(super) fn has_to_run_for(&self) -> Duration {
        match self.log_offset {
            Some(_) => RUNS_FOR.saturating_sub(self.enabled.elapsed()),
            None => Duration::ZERO,
        }
    }

    /// Where `boot.log` says so.
    pub(super) fn boot_log_line(&self) -> String {
        format!(
            "# {} loaded into the running server of base {}",
            self.layering.late.join(", "),
            self.layering.base.as_deref().unwrap_or_default()
        )
    }
}

/// How one build goes, as far as it is a matter of layers.
pub(super) struct Layers {
    /// `None`: no build of it is layered.
    server: Option<Server>,
    how: Result<Layer, Whole>,
    wanted: Option<BTreeSet<String>>,
    /// What went wrong with the base or in it.
    failed: Option<Failed>,
    /// The plugins that didn't run in the server of which the snapshot was made, if anybody has looked.
    off: Option<BTreeSet<String>>,
    has_plugins: bool,
}

/// The server that is built.
struct Server {
    /// Whose bases and record they are ([`layers::server_key`]).
    key: Digest,
    plugins: Plugins,
    record: Record,
}

struct Failed {
    layer: Layer,
    why: Failure,
}

/// Why a build isn't layered after all.
struct Failure {
    error: PropelError,
    reason: Reason,
    of: Of,
}

/// Whose doing it is, which says what a store remembers of it.
enum Of {
    /// The host's, which has no room: it has none for a whole build either.
    Room,
    /// The host's, or nobody knows. The next build may try again.
    Host,
    /// The base's: another one of its recipe takes its place.
    Base,
    /// The base's, and that of any other of its recipe.
    Server,
    /// That of the late plugins, or of the one that is named.
    Late(Fault, Option<String>),
}

/// Whether `e` says nothing of a server or its plugins: the host had no room, a disk failed, or KVM did.
fn is_the_hosts(e: &PropelError) -> bool {
    use ErrorCode::{
        BootFailed, ExpectNotMatched, GuestCrashed, InvalidArgument, PluginLoadFailed, RestoreFailed,
        StepFailed, Timeout,
    };
    !matches!(
        e.code(),
        BootFailed
            | ExpectNotMatched
            | GuestCrashed
            | InvalidArgument
            | PluginLoadFailed
            | RestoreFailed
            | StepFailed
            | Timeout
    )
}

impl Failure {
    fn new(reason: Reason, of: Of, error: PropelError) -> Failure {
        Failure { error, reason, of }
    }

    fn room(error: PropelError) -> Failure {
        Failure::new(Reason::NoRoom, Of::Room, error)
    }

    fn base(error: PropelError) -> Failure {
        let of = if is_the_hosts(&error) { Of::Host } else { Of::Base };
        Failure::new(Reason::BaseFailed, of, error)
    }

    fn snapshot(error: PropelError) -> Failure {
        Failure::new(Reason::SnapshotFailed, Of::Host, error)
    }

    fn late(error: PropelError) -> Failure {
        if is_the_hosts(&error) {
            return Failure::snapshot(error);
        }
        Failure::new(Reason::LoadFailed, Of::Late(Fault::Failed, None), error)
    }

    /// `what` was seen, which isn't an error of anybody's.
    fn seen(reason: Reason, of: Of, what: String) -> Failure {
        Failure::new(reason, of, PropelError::Internal(what))
    }

    fn not_loaded(e: late_plugins::LoadError) -> Failure {
        let (reason, of) = if e.is_refusal() {
            (Reason::Refused, Of::Late(Fault::Unfit, e.plugin))
        } else if e.is_lost {
            (Reason::LoadFailed, Of::Host)
        } else if e.changed {
            let fault = if e.theirs { Fault::Failed } else { Fault::Unfit };
            (Reason::LoadFailed, Of::Late(fault, e.plugin))
        } else if is_the_hosts(&e.error) {
            (Reason::BaseFailed, Of::Host)
        } else {
            (Reason::BaseFailed, Of::Server)
        };
        // What it says is the end of a sentence, not a request's answer.
        let error = match e.error {
            PropelError::InvalidArgument(why) | PropelError::PluginLoadFailed { message: why, .. } => {
                PropelError::Internal(why)
            }
            e => e,
        };
        Failure::new(reason, of, error)
    }

    /// What a user reads of it. `base`: its id. `late`: the names of the plugins that it got.
    fn detail(&self, base: &str, late: &[String]) -> String {
        let error = self.error.bare_message();
        match (self.reason, &self.of) {
            (Reason::NeedsStart | Reason::NeedsBake, _) => error,
            (Reason::LoadFailed | Reason::Refused, Of::Late(_, Some(plugin))) => {
                format!("{plugin} didn't load into a running server: {error}")
            }
            (Reason::LoadFailed | Reason::Refused, _) => {
                format!("{} didn't load into a running server: {error}", late.join(", "))
            }
            (Reason::SnapshotFailed, _) => format!("no snapshot could be made of base {base}: {error}"),
            _ => format!("base {base} can't be used: {error}"),
        }
    }
}

/// [`layers::Jars`] from a store and what the recipe was resolved to.
struct StoreJars<'a> {
    store: &'a Store,
    lock: &'a Lock,
}

impl layers::Jars for StoreJars<'_> {
    fn info(&self, jar: &Sha256Hex) -> std::result::Result<PluginInfo, String> {
        crate::jar::plugin_info(&self.store.blob(jar))
    }
    /// Read once: a jar with thousands of classes takes a tenth of a second.
    fn uses(&self, jar: &Sha256Hex) -> Uses {
        let known = self.store.jar_uses(jar);
        let read = std::fs::read(&known).ok();
        if let Some(uses) = read.and_then(|b| serde_json::from_slice(&b).ok()) {
            return uses;
        }
        let uses = crate::jar::uses::uses(&self.store.blob(jar)).unwrap_or_else(|e| {
            crate::logln!("layers: whom the code of {jar} asks for isn't known: {e}");
            Uses::default()
        });
        if let Err(e) = crate::fsx::write_json_volatile(&known, &uses, 0o644) {
            crate::logln!("layers: {e}");
        }
        uses
    }
    fn bytes(&self, file: &Sha256Hex) -> u64 {
        std::fs::metadata(self.store.blob(file)).map_or(0, |m| m.len())
    }
    /// One of a custom server's `seed_files` is too, which the lock doesn't name.
    fn is_from_afar(&self, jar: &Sha256Hex) -> bool {
        let is_local = |p: &LockedPlugin| matches!(p, LockedPlugin::Path { sha256, .. } if sha256 == jar);
        !self.lock.plugins.iter().any(is_local) && !self.lock.files.iter().any(|f| f.sha256 == *jar)
    }
}

impl Layers {
    fn whole(why: Whole, r: &ResolvedRecipe) -> Layers {
        Layers {
            server: None,
            how: Err(why),
            wanted: None,
            failed: None,
            off: None,
            has_plugins: r.artifacts.iter().any(|a| a.is_plugin_jar()),
        }
    }

    /// Why the build is whole, if anybody should hear of it.
    fn says(&self) -> Option<&str> {
        let why = self.how.as_ref().err();
        why.filter(|w| self.has_plugins && w.reason.is_worth_saying())
            .map(|w| &*w.detail)
    }

    /// What the manifest of a whole build says.
    pub(super) fn marks(&self) -> Map<String, Value> {
        match &self.how {
            Err(w) if self.has_plugins => mark(layers::LAYERING, json!(w.layering())),
            _ => Map::new(),
        }
    }
}

fn mark(key: &str, value: Value) -> Map<String, Value> {
    Map::from_iter([(key.to_owned(), value)])
}

impl BakedImage {
    /// The one that `m`'s guest has open.
    fn of(m: &Manifest) -> Result<BakedImage> {
        let image = m
            .artifacts
            .server_image()
            .ok_or_else(|| PropelError::Internal(format!("snapshot {} names no server image", m.id)))?;
        let is = |stat: &str, value: Value| m.stats.get(stat) == Some(&value);
        Ok(BakedImage {
            path: Path::new(&image.path).to_owned(),
            meta: ImageMeta {
                bytes: image.bytes,
                sha256: image.sha256,
            },
            kind: if is("image", json!("baked")) {
                ImageKind::Baked
            } else {
                ImageKind::FirstStart
            },
            direct: is("direct_launch", json!(true)),
        })
    }
}

impl Builder<'_> {
    /// How to build `r`, and says so if it is whole for a reason. A base that is being made makes way. `anew`:
    /// what went wrong before is forgotten.
    pub(super) fn layers(
        &self,
        r: &ResolvedRecipe,
        lock: &Lock,
        eff: &Effective,
        anew: bool,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Layers> {
        let jars = StoreJars {
            store: self.store,
            lock,
        };
        let plugins = self.may_be_layered(r, eff).and_then(|()| Plugins::of(r, &jars));
        let layers = match plugins {
            Err(why) => {
                self.make_way(&|_| false, progress)?;
                Layers::whole(why, r)
            }
            Ok(plugins) => {
                let key = layers::server_key(r);
                let assets = &self.host.assets_hash;
                let record = if anew {
                    layers::remember(self.store, &key, assets, Record::forget_trouble)?
                } else {
                    layers::remembered(self.store, &key, assets)
                };
                let now = Timestamp::now();
                let choose = |bases: &[Base]| layers::choose(&plugins, &record, bases, now);
                let mut choice = choose(&self.bases_of(&key, &jars)?);
                let fits = |base: &WantedBase| {
                    let as_if_there = |theirs| Base {
                        id: String::new(),
                        recipe_hash: base.recipe.recipe_hash(),
                        plugins: theirs,
                    };
                    choice.how.is_err()
                        && base.server == key
                        && Plugins::of(&base.recipe, &jars)
                            .is_ok_and(|theirs| choose(&[as_if_there(theirs)]).how.is_ok())
                };
                if self.make_way(&fits, progress)? {
                    choice = choose(&self.bases_of(&key, &jars)?);
                }
                // Else every build would say that there is none yet.
                if let (Err(w), Some(late)) = (&mut choice.how, &choice.wanted)
                    && w.reason == Reason::NoBase
                {
                    let base = layers::base_recipe(r, &plugins.files(late)).recipe_hash();
                    let mem = u64::from(r.vm.memory_mib) << 20;
                    if let Some(why) = record.is_broken(&base.to_string(), now) {
                        let without = plugins.names(late).join(", ");
                        let detail = format!("there is no base without {without}: {why}");
                        *w = Whole::new(Reason::BaseNotMade, detail);
                    } else if let Some(full) = self.bases.and_then(|b| b.no_room(mem)) {
                        *w = Whole::new(
                            Reason::NoRoom,
                            format!("{}, and no room for one: {full}", w.detail),
                        );
                    }
                }
                Layers {
                    has_plugins: !plugins.is_empty(),
                    server: Some(Server { key, plugins, record }),
                    how: choice.how,
                    wanted: choice.wanted,
                    failed: None,
                    off: None,
                }
            }
        };
        if let Some(why) = layers.says() {
            progress(BuildPhase::Resolve, format!("whole build: {why}"));
        }
        Ok(layers)
    }

    /// [`Bases::make_way`].
    fn make_way(
        &self,
        fits: &dyn Fn(&WantedBase) -> bool,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<bool> {
        let waits = "a base is being made that this build can use: waiting for it";
        let waited = self
            .bases
            .is_some_and(|b| b.make_way(fits, &mut || progress(BuildPhase::Resolve, waits.to_owned())));
        boot::stop_checkpoint("before the build")?;
        Ok(waited)
    }

    /// Why no build of `r` is layered here, as `Err`.
    fn may_be_layered(&self, r: &ResolvedRecipe, eff: &Effective) -> std::result::Result<(), Whole> {
        if !eff.layers {
            return Err(Whole::new(Reason::Disabled, "snapshot.layers is false"));
        }
        if self.clones.is_none() {
            return Err(Whole::new(Reason::Backend, "a build can't restore a server here"));
        }
        layers::refusal(r).map_or(Ok(()), Err)
    }

    /// The bases of the server `key` that a build can use.
    fn bases_of(&self, key: &Digest, jars: &dyn layers::Jars) -> Result<Vec<Base>> {
        let now = Timestamp::now();
        let base = |m: Manifest| {
            let r = super::recorded_recipe(self.store, &m.fingerprint.recipe_hash).ok()?;
            let is_there = self.clones == Some(CloneFrom::Hot) || snapshots::disk_ready(&m);
            (is_there && layers::server_key(&r) == *key).then_some(())?;
            Some(Base {
                recipe_hash: m.fingerprint.recipe_hash,
                plugins: Plugins::of(&r, jars).ok()?,
                id: m.id,
            })
        };
        Ok(snapshots::list(self.store)?
            .into_iter()
            .filter_map(snapshots::Entry::ok)
            .filter(|m| layers::is_base(m) && m.state == SnapshotState::Ready)
            .filter(|m| crate::eligibility::check(m, self.host, now, &super::FsProbe).is_eligible())
            .filter_map(base)
            .collect())
    }

    /// Notes which plugins don't run in the subject's server, which has been warmed up, if that says so.
    pub(super) fn see_who_is_off(
        &self,
        layers: &mut Layers,
        subject: &Subject,
        timings: &mut BTreeMap<String, f64>,
    ) {
        let Some(Server { plugins, .. }) = layers.server.as_ref().filter(|s| !s.plugins.is_empty()) else {
            return;
        };
        let abort = || boot::stop_checkpoint("while its plugins were looked at");
        let t = Instant::now();
        match late_plugins::running(&subject.vm.handle().vsock(), abort) {
            Ok(running) => layers.off = Some(plugins.off(&running)),
            Err(e) => crate::logln!("layers: which plugins run after a start isn't known: {e}"),
        }
        timings.insert("checks".to_owned(), ms_since(t));
    }

    /// The build of `r` has succeeded, as `layers` says: remembers that, and what went wrong on the way.
    pub(super) fn built(&self, layers: Layers, r: &ResolvedRecipe, lock: &Lock) -> Option<Wish> {
        let Server { key, plugins, .. } = layers.server?;
        let (now, off) = (Timestamp::now(), layers.off.as_ref());
        let record = layers::remember(self.store, &key, &self.host.assets_hash, |record| {
            if let Some(Failed { layer, why }) = &layers.failed {
                let error = &why.error.bare_message();
                match &why.of {
                    Of::Room | Of::Host => {}
                    Of::Base => record.broken(&layer.base.id, error, now),
                    Of::Server => record.broken(&layer.base.recipe_hash.to_string(), error, now),
                    Of::Late(fault, whose) => {
                        let (late, whose) = (&layer.late, whose.as_deref());
                        record.failed(&plugins, late, whose, error, *fault, off, now);
                    }
                }
            } else if let Ok(layer) = &layers.how {
                record.loaded(&layer.late);
            }
            record.built(&plugins, off, now);
        });
        let record = record
            .inspect_err(|e| crate::logln!("propel-engine serve: layers: {e}"))
            .ok()?;
        let wanted = if layers.failed.is_some() {
            // Another one than before: with the plugin in it that didn't load, or in place of one that is
            // broken.
            let jars = StoreJars {
                store: self.store,
                lock,
            };
            let bases = self.bases_of(&key, &jars).ok()?;
            layers::choose(&plugins, &record, &bases, now).wanted
        } else {
            layers.wanted
        };
        let base = wanted.map(|late| WantedBase {
            recipe: layers::base_recipe(r, &plugins.files(&late)),
            without: plugins.names(&late),
            plugins: plugins.without(&late),
            line_up: plugins.line_up(),
            lock: lock.clone(),
            server: key,
        });
        let is_sound = |b: &WantedBase| {
            let hash = b.recipe.recipe_hash().to_string();
            record.is_broken(&hash, now).is_none()
        };
        Some(Wish {
            base: base.filter(is_sound),
            server: key,
            plugins,
        })
    }

    /// The snapshot of `r` made of the base that `layers` has for it. `None`: it is to be built whole,
    /// from the start or because this didn't work out, which `layers` then says.
    pub(super) fn layered(
        &self,
        r: &ResolvedRecipe,
        fp: &Fingerprint,
        eff: &Effective,
        layers: &mut Layers,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Option<(Manifest, Option<DiskReport>)>> {
        let (Some(server), Ok(layer)) = (&layers.server, &layers.how) else {
            return Ok(None);
        };
        // What a try took isn't what the snapshot took.
        let mut own = timings.clone();
        let made = self.load_into_base(r, fp, eff, server, layer, &mut own, progress);
        let why = match made {
            Ok((m, disk, off)) => {
                *timings = own;
                snapshots::mark_restored(self.store, &layer.base.id);
                layers.off = Some(off);
                return Ok(Some((m, disk)));
            }
            Err(why) => why,
        };
        boot::stop_checkpoint("while the plugins were loaded into a base")?;
        if matches!(why.of, Of::Room) {
            return Err(why.error);
        }
        let whole = Whole::new(
            why.reason,
            why.detail(&layer.base.id, &server.plugins.names(&layer.late)),
        );
        progress(BuildPhase::Boot, format!("whole build: {}", whole.detail));
        layers.failed = Some(Failed {
            layer: layer.clone(),
            why,
        });
        layers.how = Err(whole);
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn load_into_base(
        &self,
        r: &ResolvedRecipe,
        fp: &Fingerprint,
        eff: &Effective,
        server: &Server,
        layer: &Layer,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> std::result::Result<(Manifest, Option<DiskReport>, BTreeSet<String>), Failure> {
        let mut subject = self.restore(r, eff, &layer.base.id, timings, progress)?;
        // Once its memory can't be read any more, its guest answers nobody, and no plugin has a part in that.
        let lost = subject.vm.lost();
        let done = boot::with_cancel(lost.clone(), || {
            self.bring_up_to_date(r, eff, server, layer, &mut subject, timings, progress)
        });
        let (marks, off) = done.map_err(|why| subject.vm.memory_failure().map_or(why, Failure::base))?;
        let taken = self.take(r, fp.clone(), subject, eff, marks, timings, progress);
        let (m, disk) = taken.map_err(|e| match e.code() {
            ErrorCode::GuestCrashed if lost.load(Ordering::SeqCst) => Failure::base(e),
            _ => Failure::snapshot(e),
        })?;
        Ok((m, disk, off))
    }

    /// Makes the server of a base, just restored, the one that `r` describes: what the snapshot's manifest says
    /// of that, and the plugins that are off in it.
    #[allow(clippy::too_many_arguments)]
    fn bring_up_to_date(
        &self,
        r: &ResolvedRecipe,
        eff: &Effective,
        server: &Server,
        layer: &Layer,
        subject: &mut Subject,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> std::result::Result<(Map<String, Value>, BTreeSet<String>), Failure> {
        let vsock = subject.vm.handle().vsock();
        // A base is made without anybody's `--fail-on-log`.
        if let Some(line) = unwanted(&vsock, 0, eff).map_err(Failure::snapshot)? {
            let what = format!("its server logged: {}", line.text);
            return Err(Failure::seen(Reason::BaseFailed, Of::Server, what));
        }
        let mut loaded = Loaded {
            layering: Layering {
                used: true,
                base: Some(layer.base.id.clone()),
                ..Layering::default()
            },
            log_offset: None,
            enabled: Instant::now(),
        };
        // None are late if the recipe only lost some.
        if !layer.late.is_empty() {
            self.load(
                &vsock,
                &server.plugins,
                &layer.late,
                &mut loaded,
                timings,
                progress,
            )?;
        }
        let from = loaded.log_offset;
        subject.loaded = Some(loaded);
        // What the late plugins do counts, and so does what the server does with them.
        let of_plugins = if from.is_some() {
            Failure::late
        } else {
            Failure::snapshot
        };
        self.warm(r, subject, timings, progress).map_err(of_plugins)?;
        let t = Instant::now();
        if let Some(from) = from {
            self.look_at_log(r, eff, &vsock, from, &server.plugins.names(&layer.late))?;
        }
        let off = self.look_at_plugins(server, layer, &vsock)?;
        timings.insert("checks".to_owned(), ms_since(t));
        let mut marks = Map::new();
        if let Some(l) = &mut subject.loaded {
            let is_off = |p: &String| format!("{p} is off, as after a start");
            let more: Vec<_> = server.plugins.names(&off).iter().map(is_off).collect();
            tell(&mut l.layering, more, progress);
            marks = mark(layers::LAYERING, json!(l.layering));
        }
        Ok((marks, off))
    }

    /// Whether the late plugins called `names` have logged from `from` on that a start would have been another.
    fn look_at_log(
        &self,
        r: &ResolvedRecipe,
        eff: &Effective,
        vsock: &Path,
        from: u64,
        names: &[String],
    ) -> std::result::Result<(), Failure> {
        if let Some(line) = unwanted(vsock, from, eff).map_err(Failure::snapshot)? {
            let what = format!("the server logged: {}", line.text);
            let of = Of::Late(Fault::Failed, None);
            return Err(Failure::seen(Reason::LoadFailed, of, what));
        }
        if r.only_a_bake_is_online()
            && let Some(line) = logged(vsock, from, misses_network).map_err(Failure::snapshot)?
        {
            let what = format!(
                "{} found no network, which a bake would have given: {}",
                names.join(", "),
                line.text
            );
            return Err(Failure::seen(
                Reason::NeedsBake,
                Of::Late(Fault::Unfit, None),
                what,
            ));
        }
        Ok(())
    }

    /// The plugins that are off in the server at `vsock`, which has been through all: none that runs after a
    /// start, as far as the last one showed.
    fn look_at_plugins(
        &self,
        server: &Server,
        layer: &Layer,
        vsock: &Path,
    ) -> std::result::Result<BTreeSet<String>, Failure> {
        let Server { plugins, record, .. } = server;
        if plugins.is_empty() {
            return Ok(BTreeSet::new());
        }
        let abort = || boot::stop_checkpoint("while its plugins were looked at");
        let off = plugins.off(&late_plugins::running(vsock, abort).map_err(Failure::snapshot)?);
        let line_up = plugins.line_up();
        let is_news = |k: &&String| record.ran(&line_up, plugins, k) != Some(false);
        let news: BTreeSet<String> = off.iter().filter(is_news).cloned().collect();
        if news.is_empty() {
            return Ok(off);
        }
        let what = format!("{} was off before the snapshot", plugins.names(&news).join(", "));
        let late = plugins.names(&news.intersection(&layer.late).cloned().collect());
        let of = if layer.late.is_empty() {
            // The base is as it was, but its recipe had more plugins when it was made.
            Of::Host
        } else if late.is_empty() {
            Of::Late(Fault::Unfit, None)
        } else {
            Of::Late(Fault::Failed, late.into_iter().next())
        };
        Err(Failure::seen(Reason::LoadFailed, of, what))
    }

    /// Restores base `id` in the room that a boot of `r` would have.
    fn restore(
        &self,
        r: &ResolvedRecipe,
        eff: &Effective,
        id: &str,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> std::result::Result<Subject, Failure> {
        let op = store::op_id();
        let t_critical = Instant::now();
        let mem_bytes = u64::from(r.vm.memory_mib) << 20;
        let (room, copy_room, staged) = self
            .admit_snapshot_vm(&op, mem_bytes, eff, progress)
            .map_err(Failure::room)?;
        progress(BuildPhase::Boot, format!("restoring base {id}"));
        let t = Instant::now();
        // From here on nobody removes it to make room ([`snapshots::drop_a_base`]). Sooner this build may have
        // itself: no base keeps anybody from their room.
        let held = crate::fsx::lock_file_shared(&snapshots::tier_lock_path(self.store, id));
        let held = held.map_err(Failure::snapshot)?;
        let m = snapshots::load(self.store, id).map_err(|e| match e {
            PropelError::NotFound { .. } => {
                let went = "it went, to make room for this build".to_owned();
                Failure::seen(Reason::NoRoom, Of::Host, went)
            }
            e => Failure::base(e),
        })?;
        let image = BakedImage::of(&m).map_err(Failure::base)?;
        let memory = match self.clones {
            Some(CloneFrom::Hot) => {
                let hot = m.artifacts.mem.tiers.hot.as_ref();
                let hot = hot.filter(|_| snapshots::hot_ready_as(&m, Some(&self.hot_kind)));
                let hot = hot.ok_or_else(|| PropelError::restore_failed("its memory is gone"));
                CloneMemory::Hot(hot.map_err(Failure::base)?.path.clone().into())
            }
            _ => CloneMemory::Chunks(self.store.snapshot_dir(id)),
        };
        let vm = self
            .hv
            .restore(&CloneSpec {
                id: format!("{SNAPSHOT_VM}{}", store::op_suffix(&op)),
                vmstate: self.store.snapshot_dir(id).join(store::VMSTATE),
                memory,
                drives: crate::instance::drives(&m.artifacts, false),
                mem_mib: r.vm.memory_mib,
                egress: r.launch_config().network.egress,
                extra_ports: r.network.ports.clone(),
                ready_timeout: ANSWER_TIMEOUT,
                started: self.fills(room.as_ref()),
            })
            .map_err(Failure::base)?;
        timings.insert("restore".to_owned(), ms_since(t));
        let subject = Subject {
            allocating: None,
            _instance: RemoveOnDrop::new(&vm.handle().dir),
            vm,
            staged,
            copy_room,
            room,
            op,
            t_critical,
            image,
            loaded: None,
            _base: Some(held),
        };
        Ok(self.stage_ahead(subject, mem_bytes, eff.keep))
    }

    /// Loads the plugins called `late` into the server at `vsock`, and says in `loaded` how it went.
    fn load(
        &self,
        vsock: &Path,
        plugins: &Plugins,
        late: &BTreeSet<String>,
        loaded: &mut Loaded,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> std::result::Result<(), Failure> {
        let file = |(dest, sha256): (String, Sha256Hex)| {
            let path = self.store.blob(&sha256);
            let bytes = std::fs::metadata(&path).map_err(|e| PropelError::io("read", &path, e))?;
            Ok(PluginFile {
                dest,
                sha256,
                bytes: bytes.len(),
                path,
            })
        };
        let files = plugins.files(late).into_iter().map(file);
        let files = files.collect::<Result<Vec<_>>>().map_err(Failure::snapshot)?;
        let names = plugins.names(late);
        progress(BuildPhase::Boot, format!("loading {} into it", names.join(", ")));

        let t = Instant::now();
        let abort = || boot::stop_checkpoint("while plugins were loaded");
        let got = late_plugins::load(vsock, &files, PLUGINS_TIMEOUT, abort).map_err(Failure::not_loaded)?;
        loaded.enabled = Instant::now();
        timings.insert("load_plugins".to_owned(), ms_since(t));

        // Which of the base's plugins are off is looked at later, and compared with a start's.
        let (theirs, others): (Vec<_>, Vec<_>) = got.unlike.into_iter().partition(|u| u.plugin.is_some());
        let mut problems = got.problems;
        problems.retain(|p| others.iter().all(|u| u.what != *p));
        problems.extend(plugins.undeclared(late));
        tell(&mut loaded.layering, problems, progress);
        if let Some(u) = theirs.into_iter().next() {
            let of = Of::Late(Fault::Unfit, u.plugin);
            return Err(Failure::seen(Reason::NeedsStart, of, u.what));
        }
        // Paper has a spark of its own, and then takes no other.
        let is_asked = |k: &&String| *k != "spark";
        let said: BTreeSet<_> = got.plugins.iter().map(|p| plugin_key(&p.name)).collect();
        if !said.iter().filter(is_asked).eq(late.iter().filter(is_asked)) {
            let said: Vec<_> = got.plugins.iter().map(|p| &*p.name).collect();
            let what = format!("the server says that it loaded {}", said.join(", "));
            let of = Of::Late(Fault::Failed, None);
            return Err(Failure::seen(Reason::LoadFailed, of, what));
        }
        loaded.log_offset = Some(got.log_offset);
        loaded.layering.late = got.plugins.into_iter().map(|p| p.name).collect();
        Ok(())
    }

    /// Makes a base that a build wanted, unless it is there by now. Whoever calls this has seen to it that
    /// the store has room for one more.
    ///
    /// Of its plugins none may be off that runs after a start with every plugin: it would stay off in whatever
    /// is made of the base. That one needs one that the base is without, whatever it says of itself. This is
    /// remembered, and the next base is without both.
    pub fn make_base(
        &self,
        want: &WantedBase,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Option<Manifest>> {
        let _lock = self.store.lock_shared()?;
        self.hot_env.mount(&self.hot_kind)?;
        let r = &want.recipe;
        let hash = r.recipe_hash();
        let jars = StoreJars {
            store: self.store,
            lock: &want.lock,
        };
        let assets = &self.host.assets_hash;
        let record = layers::remembered(self.store, &want.server, assets);
        let now = Timestamp::now();
        let is_it = |b: &Base| b.recipe_hash == hash && record.is_sound(b, now);
        if self.bases_of(&want.server, &jars)?.iter().any(is_it) {
            return Ok(None);
        }
        let plugins = &want.plugins;
        let without = want.without.iter().map(|n| plugin_key(n)).collect();
        self.record_recipe(r, &want.lock)?;
        let eff = Effective {
            name: None,
            max_age_s: r.snapshot.max_age_s,
            // The tier that a build restores it from, and it is there with the base.
            keep: match self.clones {
                Some(CloneFrom::Hot) => Keep::Hot,
                _ => Keep::Disk,
            },
            fail_on_log: regex::RegexSet::empty(),
            layers: false,
        };
        let mut timings = BTreeMap::new();
        // Those that ran beside the others, and those of which nobody knows.
        let (mut need, mut unknown) = (BTreeSet::new(), BTreeSet::new());
        let mut make = || {
            let (image, _) = self.image(r, true, &mut timings, progress)?;
            boot::stop_checkpoint("before the snapshot boot")?;
            let subject = self.boot(r, &image, &eff, &mut timings, progress)?;
            self.warm(r, &subject, &mut timings, progress)?;
            let abort = || boot::stop_checkpoint("while its plugins were looked at");
            let off = plugins.off(&late_plugins::running(&subject.vm.handle().vsock(), abort)?);
            for k in off {
                match record.ran(&want.line_up, plugins, &k) {
                    Some(true) => drop(need.insert(k)),
                    Some(false) => {}
                    None => drop(unknown.insert(k)),
                }
            }
            if !need.is_empty() || !unknown.is_empty() {
                let off = plugins.names(&need.union(&unknown).cloned().collect());
                return Err(PropelError::Internal(format!(
                    "{} was off in a server without {}",
                    off.join(", "),
                    want.without.join(", ")
                )));
            }
            let mut marks = mark(layers::BASE_WITHOUT, json!(want.without));
            marks.insert(layers::BASE_WITH.to_owned(), json!(plugins.all_names()));
            let fp = fingerprint(r, self.host);
            self.take(r, fp, subject, &eff, marks, &mut timings, progress)
        };
        let made = make();
        let (hash, now) = (hash.to_string(), Timestamp::now());
        let remember = |change: &dyn Fn(&mut Record)| {
            layers::remember(self.store, &want.server, assets, |record| change(record))
        };
        let error = match made {
            Ok((m, _)) => {
                remember(&|record| record.made(&hash, plugins, &without))?;
                return Ok(Some(m));
            }
            Err(e) => e,
        };
        let why = &error.bare_message();
        if !need.is_empty() {
            remember(&|record| record.off(plugins, &need, &without, why, now))?;
        } else if !unknown.is_empty()
            // It gives way to all others: what took too long did because of them.
            || !(boot::stop_requested() || is_the_hosts(&error) || boot::took_too_long(&error))
        {
            remember(&|record| record.broken(&hash, why, now))?;
        }
        Err(error)
    }

    /// The server image of the recipe that the layered snapshot `m` was built from, with every plugin in
    /// it: made now, unless it was before.
    pub fn own_image(
        &self,
        m: &Manifest,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(std::path::PathBuf, ImageMeta)> {
        let recipe = super::recorded_recipe(self.store, &m.fingerprint.recipe_hash);
        let r = recipe.map_err(|e| match e {
            PropelError::NotFound { .. } => PropelError::InvalidArgument(format!(
                "snapshot {} has no server image with all its plugins, as some were loaded into the running \
                 server, and this host doesn't have the recipe to make one from: build the recipe here, or push \
                 a snapshot that was built with --no-layers",
                m.id
            )),
            e => e,
        })?;
        let (image, _) = self.image(&r, false, &mut BTreeMap::new(), progress)?;
        Ok((image.path, image.meta))
    }
}

/// Adds `problems` to what `layering` says, and says them now.
fn tell(layering: &mut Layering, problems: Vec<String>, progress: &mut dyn FnMut(BuildPhase, String)) {
    for p in &problems {
        progress(BuildPhase::Boot, format!("late plugins: {p}"));
    }
    layering.problems.extend(problems);
}

/// The first line from `from` on that `--fail-on-log` looks for.
fn unwanted(vsock: &Path, from: u64, eff: &Effective) -> Result<Option<LogLine>> {
    let patterns = &eff.fail_on_log;
    if patterns.is_empty() {
        return Ok(None);
    }
    logged(vsock, from, |l| patterns.is_match(l))
}

/// The first line that the server at `vsock` logged from `from` on and that `is_it`.
fn logged(vsock: &Path, from: u64, is_it: impl Fn(&str) -> bool) -> Result<Option<LogLine>> {
    let (mut ctl, _) = Control::connect(vsock, super::CONTROL_TIMEOUT)?;
    let mut found = None;
    ctl.drain_logs(from, super::CONTROL_TIMEOUT, |mut l| {
        l.text = crate::console::strip_ansi(&l.text);
        if found.is_none() && is_it(&l.text) {
            found = Some(l);
        }
        Ok(())
    })?;
    Ok(found)
}
