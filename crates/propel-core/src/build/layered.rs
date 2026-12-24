//! A snapshot made of a base: restored, given the plugins that changed, and made a snapshot again. Which
//! plugins those are, and which base there is for them, is [`crate::layers`]' to say.
//!
//! - **The snapshot is the one that a whole build would have made, or the build goes whole, or whoever
//!   builds is told what differs.** The agent in the server says what it sees ([`late_plugins::Loaded`]);
//!   that a plugin wanted a network, which only a bake would have given it, is in the log ([`OFFLINE`]); and
//!   a base in which a plugin doesn't run is none ([`Builder::make_base`]).
//! - **No build is lost to this, and none is slower for its want of a base.** Whatever goes wrong here,
//!   the build goes on whole and its result is that one's, an error too. The exceptions are a cancel, and
//!   a want of room: a whole build needs as much. A base is made afterwards ([`Builder::make_base`]), when
//!   the caller has their snapshot.
//! - **What is there is the recipe's**: its fingerprint, its recorded recipe, its warmup lines and settle
//!   after the plugins came. Only the server image is the base's, as the guest has it open: whoever wants a
//!   server directory with every plugin makes the recipe's own ([`Builder::own_image`]).
//! - What failed is remembered once the whole build has succeeded, so it isn't tried in every build. Whose
//!   fault it was ([`Of`]) says what isn't tried again: nothing at all, if it was the host's.

use super::{
    BakedImage, Builder, Effective, ImageKind, ImageMeta, Keep, SNAPSHOT_VM, Subject, fingerprint, ms_since,
};
use crate::boot;
use crate::digest::{Digest, Sha256Hex};
use crate::fsx::RemoveOnDrop;
use crate::jar::{PluginInfo, plugin_key};
use crate::late_plugins::{self, PluginFile};
use crate::layers::{self, Base, Fault, Layer, Plugins, Reason, Whole};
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

/// A base that is worth making ([`super::Built::wants_base`]).
#[derive(Debug, Clone, PartialEq)]
pub struct WantedBase {
    pub recipe: ResolvedRecipe,
    /// The names of the plugins that it is without.
    pub without: Vec<String>,
    lock: Lock,
    /// Whose it is ([`layers::server_key`]).
    pub server: Digest,
}

/// What a base got.
pub(super) struct Loaded {
    layering: Layering,
    /// Where the server's log stood before. `None`: it got nothing.
    pub(super) log_offset: Option<u64>,
}

impl Loaded {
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
    /// Whose bases and record they are, and its plugins. `None`: no build of it is layered.
    server: Option<(Digest, Plugins)>,
    how: Result<Layer, Whole>,
    wanted: Option<BTreeSet<String>>,
    /// What went wrong with the base or in it.
    failed: Option<Failed>,
    has_plugins: bool,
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

impl Failure {
    fn room(error: PropelError) -> Failure {
        let (reason, of) = (Reason::NoRoom, Of::Room);
        Failure { error, reason, of }
    }

    fn base(error: PropelError) -> Failure {
        let (reason, of) = (Reason::BaseFailed, Of::Base);
        Failure { error, reason, of }
    }

    fn snapshot(error: PropelError) -> Failure {
        let (reason, of) = (Reason::SnapshotFailed, Of::Host);
        Failure { error, reason, of }
    }

    fn late(error: PropelError) -> Failure {
        let (reason, of) = (Reason::LoadFailed, Of::Late(Fault::Failed, None));
        Failure { error, reason, of }
    }

    /// The server isn't the one that a start gives: `reason` says what of a start it lacks.
    fn unlike(reason: Reason, plugin: Option<String>, what: String) -> Failure {
        let (error, of) = (PropelError::Internal(what), Of::Late(Fault::Unlike, plugin));
        Failure { error, reason, of }
    }

    fn not_loaded(e: late_plugins::LoadError) -> Failure {
        let (reason, of) = if e.is_refusal() {
            (Reason::Refused, Of::Late(Fault::Refused, e.plugin))
        } else if e.changed {
            (Reason::LoadFailed, Of::Late(Fault::Failed, e.plugin))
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
        Failure { error, reason, of }
    }

    /// What a user reads of it. `base`: its id. `late`: the names of the plugins that it got.
    fn detail(&self, base: &str, late: &[String]) -> String {
        let error = self.error.bare_message();
        match &self.of {
            Of::Late(Fault::Unlike, _) => error,
            Of::Late(_, plugin) => {
                let whose = plugin.clone().unwrap_or_else(|| late.join(", "));
                format!("{whose} didn't load into a running server: {error}")
            }
            Of::Room | Of::Host if self.reason == Reason::SnapshotFailed => {
                format!("no snapshot could be made of base {base}: {error}")
            }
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
    /// How to build `r`, and says so if it is whole for a reason. A base that is being made makes way.
    pub(super) fn layers(
        &self,
        r: &ResolvedRecipe,
        lock: &Lock,
        eff: &Effective,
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
                let record = layers::remembered(self.store, &key, &self.host.assets_hash);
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
                    server: Some((key, plugins)),
                    how: choice.how,
                    wanted: choice.wanted,
                    failed: None,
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

    /// The build of `r` has succeeded, as `layers` says: remembers that, and what went wrong on the way.
    /// Answers the base that would make the next one quicker.
    pub(super) fn built(&self, layers: Layers, r: &ResolvedRecipe, lock: &Lock) -> Option<WantedBase> {
        let (key, plugins) = layers.server?;
        let now = Timestamp::now();
        let record = layers::remember(self.store, &key, &self.host.assets_hash, |record| {
            if let Some(Failed { layer, why }) = &layers.failed {
                let error = why.error.bare_message();
                match &why.of {
                    Of::Room | Of::Host => {}
                    Of::Base => record.broken(&layer.base.id, error, now),
                    Of::Server => record.broken(&layer.base.recipe_hash.to_string(), error, now),
                    Of::Late(fault, whose) => {
                        record.failed(&plugins, &layer.late, whose.as_deref(), &error, *fault, now);
                    }
                }
            }
            record.built(&plugins);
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
        let late = wanted?;
        let recipe = layers::base_recipe(r, &plugins.files(&late));
        let is_broken = record.is_broken(&recipe.recipe_hash().to_string(), now).is_some();
        (!is_broken).then(|| WantedBase {
            recipe,
            without: plugins.names(&late),
            lock: lock.clone(),
            server: key,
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
        let (Some((_, plugins)), Ok(layer)) = (&layers.server, &layers.how) else {
            return Ok(None);
        };
        // What a try took isn't what the snapshot took.
        let mut own = timings.clone();
        let made = self.load_into_base(r, fp, eff, plugins, layer, &mut own, progress);
        let why = match made {
            Ok(made) => {
                *timings = own;
                snapshots::mark_restored(self.store, &layer.base.id);
                return Ok(Some(made));
            }
            Err(why) => why,
        };
        boot::stop_checkpoint("while the plugins were loaded into a base")?;
        if matches!(why.of, Of::Room) {
            return Err(why.error);
        }
        let whole = Whole::new(
            why.reason,
            why.detail(&layer.base.id, &plugins.names(&layer.late)),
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
        plugins: &Plugins,
        layer: &Layer,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> std::result::Result<(Manifest, Option<DiskReport>), Failure> {
        let mut subject = self.restore(r, eff, &layer.base.id, timings, progress)?;
        let vsock = subject.vm.handle().vsock();
        let names = plugins.names(&layer.late);
        let mut loaded = Loaded {
            layering: Layering {
                used: true,
                base: Some(layer.base.id.clone()),
                ..Layering::default()
            },
            log_offset: None,
        };
        // None are late if the recipe only lost some.
        if !names.is_empty() {
            progress(BuildPhase::Boot, format!("loading {} into it", names.join(", ")));
            let t = Instant::now();
            let got = self.load(&vsock, &plugins.files(&layer.late))?;
            timings.insert("load_plugins".to_owned(), ms_since(t));
            for p in &got.problems {
                progress(BuildPhase::Boot, format!("late plugins: {p}"));
            }
            if let Some(u) = got.unlike.into_iter().next() {
                let mut why = Failure::unlike(Reason::NeedsStart, u.plugin, u.what);
                if matches!(why.of, Of::Late(_, None)) {
                    (why.reason, why.of) = (Reason::BaseFailed, Of::Server);
                }
                return Err(why);
            }
            loaded.log_offset = Some(got.log_offset);
            loaded.layering.late = got.plugins.into_iter().map(|p| p.name).collect();
            loaded.layering.problems = got.problems;
        }
        let from = loaded.log_offset;
        if let Some(line) = logged(&vsock, 0, &eff.fail_on_log).map_err(Failure::snapshot)? {
            let error = PropelError::Internal(format!("the server logged: {}", line.text));
            // What the base logged is only of this build's concern.
            return Err(match from {
                Some(from) if line.offset >= from => Failure::late(error),
                _ => Failure {
                    of: Of::Host,
                    ..Failure::base(error)
                },
            });
        }
        subject.loaded = Some(loaded);
        let subject = subject;
        // The warmup lines are the plugins' commands, if there are any.
        let of_plugins = if from.is_some() {
            Failure::late
        } else {
            Failure::snapshot
        };
        self.warm(r, &subject, timings, progress).map_err(of_plugins)?;
        if let Some(from) = from.filter(|_| r.only_a_bake_is_online())
            && let Some(line) = logged(&vsock, from, &OFFLINE).map_err(Failure::snapshot)?
        {
            return Err(Failure::unlike(
                Reason::NeedsBake,
                None,
                format!(
                    "{} found no network, which a bake would have given: {}",
                    names.join(", "),
                    line.text
                ),
            ));
        }
        let marks = subject
            .loaded
            .as_ref()
            .map_or_else(Map::new, |l| mark(layers::LAYERING, json!(l.layering)));
        self.take(r, fp.clone(), subject, eff, marks, timings, progress)
            .map_err(Failure::snapshot)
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
        let mut m = snapshots::load(self.store, id).map_err(Failure::base)?;
        let image = BakedImage::of(&m).map_err(Failure::base)?;
        // Held until the VM has it open.
        let (memory, _held) = match self.clones {
            Some(CloneFrom::Hot) => {
                let kind = Some(&self.hot_kind);
                let hot = snapshots::pin_hot(self.store, &mut m, kind, self.hot_env, |_| Ok(()), |_| false)
                    .map_err(Failure::base)?;
                (CloneMemory::Hot(hot.path.clone()), Some(hot))
            }
            _ => (CloneMemory::Chunks(self.store.snapshot_dir(id)), None),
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
        };
        Ok(self.stage_ahead(subject, mem_bytes))
    }

    fn load(
        &self,
        vsock: &Path,
        files: &BTreeMap<String, Sha256Hex>,
    ) -> std::result::Result<late_plugins::Loaded, Failure> {
        let file = |(dest, sha256): (&String, &Sha256Hex)| {
            let path = self.store.blob(sha256);
            let bytes = std::fs::metadata(&path).map_err(|e| PropelError::io("read", &path, e))?;
            Ok(PluginFile {
                dest: dest.clone(),
                sha256: *sha256,
                bytes: bytes.len(),
                path,
            })
        };
        let files = files
            .iter()
            .map(file)
            .collect::<Result<Vec<_>>>()
            .map_err(Failure::snapshot)?;
        let abort = || boot::stop_checkpoint("while plugins were loaded");
        late_plugins::load(vsock, &files, PLUGINS_TIMEOUT, abort).map_err(Failure::not_loaded)
    }

    /// Makes a base that a build wanted, unless it is there by now. Whoever calls this has seen to it that
    /// the store has room for one more.
    ///
    /// All its plugins have to run in it. One that doesn't stays off in whatever is made of it, though a
    /// start with every plugin may have it run: it needs one that it is without, whatever it says of
    /// itself. That is remembered, and the next base is without both.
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
        let plugins = Plugins::of(r, &jars).map_err(|w| PropelError::Internal(w.detail))?;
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
        let mut off = BTreeSet::new();
        let mut make = || {
            let (image, _) = self.image(r, true, &mut timings, progress)?;
            boot::stop_checkpoint("before the snapshot boot")?;
            let subject = self.boot(r, &image, &eff, &mut timings, progress)?;
            self.warm(r, &subject, &mut timings, progress)?;
            let abort = || boot::stop_checkpoint("while its plugins were looked at");
            off = plugins.off(&late_plugins::running(&subject.vm.handle().vsock(), abort)?);
            if !off.is_empty() {
                let (off, without) = (plugins.names(&off).join(", "), want.without.join(", "));
                return Err(PropelError::Internal(format!(
                    "{off} doesn't run without {without}"
                )));
            }
            let marks = mark(layers::BASE_WITHOUT, json!(want.without));
            let fp = fingerprint(r, self.host);
            self.take(r, fp, subject, &eff, marks, &mut timings, progress)
        };
        let error = match make() {
            Ok((m, _)) => return Ok(Some(m)),
            Err(e) => e,
        };
        let is_hosts = boot::stop_requested()
            || error.code() == ErrorCode::CapacityExhausted
            || boot::took_too_long(&error);
        if !is_hosts {
            layers::remember(self.store, &want.server, assets, |record| {
                if off.is_empty() {
                    record.broken(&hash.to_string(), error.bare_message(), Timestamp::now());
                } else {
                    record.off(&off, &want.without.iter().map(|n| plugin_key(n)).collect());
                }
            })?;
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

/// The first line that the server at `vsock` logged from `from` on and one of `patterns` matches.
fn logged(vsock: &Path, from: u64, patterns: &regex::RegexSet) -> Result<Option<LogLine>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let (mut ctl, _) = Control::connect(vsock, super::CONTROL_TIMEOUT)?;
    let mut found = None;
    ctl.drain_logs(from, super::CONTROL_TIMEOUT, |mut l| {
        l.text = crate::console::strip_ansi(&l.text);
        if found.is_none() && patterns.is_match(&l.text) {
            found = Some(l);
        }
        Ok(())
    })?;
    Ok(found)
}
