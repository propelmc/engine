//! A snapshot made of a base: restored, given the plugins that changed, and made a snapshot again. Which
//! plugins those are, and which base there is for them, is [`crate::layers`]' to say.
//!
//! - **No build is lost to this, and none is slower for its want of a base.** Whatever goes wrong here,
//!   the build goes on whole and its result is that one's, an error too. The exceptions are a cancel, and
//!   a want of room: a whole build needs as much. A base is made afterwards ([`Builder::make_base`]), when
//!   the caller has their snapshot.
//! - **What is there is the recipe's**: its fingerprint, its recorded recipe, its warmup lines and settle
//!   after the plugins came. Only the server image is the base's, as the guest has it open: whoever wants a
//!   server directory with every plugin makes the recipe's own ([`Builder::own_image`]).
//! - What failed is remembered once the whole build has succeeded, so it isn't tried in every build.

use super::{
    BakedImage, Builder, Effective, ImageKind, ImageMeta, SNAPSHOT_VM, Subject, fingerprint, ms_since,
};
use crate::boot;
use crate::digest::{Digest, Sha256Hex};
use crate::fsx::RemoveOnDrop;
use crate::jar::PluginInfo;
use crate::late_plugins::{self, PluginFile};
use crate::layers::{self, Base, Layer, Plugins, Whole};
use crate::lock::{Lock, LockedPlugin};
use crate::manifest::{Fingerprint, ImageRole, Manifest, SnapshotState};
use crate::resolved::ResolvedRecipe;
use crate::snapshots::{self, DiskReport};
use crate::store::{self, Store};
use crate::vm::{CloneMemory, CloneSpec};
use crate::vsock::Control;
use crate::{PropelError, Result};
use jiff::Timestamp;
use propel_proto::ErrorCode;
use propel_proto::api::{BuildPhase, Layering};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

/// [`Whole::reason`] where a base is missing and none can be made.
const NO_ROOM: &str = "no_room";
/// How long the plugins may take to load.
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// From the base's clock step to its server's answer. It takes some ms, or something is wrong.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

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
    /// What its server image is named by, besides its recipe ([`layers::Record::image_mark`]).
    image_mark: String,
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
    of: Of,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Of {
    /// The host: a whole build has the same.
    Room,
    Base,
    /// The plugins, or what came after them. `refused`: the base will never take them.
    Late {
        refused: bool,
    },
}

impl Of {
    fn failed(self) -> impl FnOnce(PropelError) -> Failure {
        move |error| Failure { error, of: self }
    }
}

const LATE: Of = Of::Late { refused: false };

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
    fn is_from_afar(&self, jar: &Sha256Hex) -> bool {
        self.lock
            .plugins
            .iter()
            .any(|p| p.sha256() == *jar && !matches!(p, LockedPlugin::Path { .. }))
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
        match &self.how {
            // Nothing to do about it, or it was asked for.
            Err(w)
                if matches!(
                    w.reason,
                    "first_build" | "server_type" | "backend" | Layering::DISABLED
                ) =>
            {
                None
            }
            Err(w) if self.has_plugins => Some(&w.detail),
            _ => None,
        }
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
            .images
            .iter()
            .find(|i| i.role == ImageRole::Server)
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
                let record = layers::remembered(self.store, &key);
                let choose = |bases: &[Base]| layers::choose(&plugins, &record, bases, Timestamp::now());
                let mut choice = choose(&self.bases_of(&key, &jars, false)?);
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
                    choice = choose(&self.bases_of(&key, &jars, false)?);
                }
                // Else every build would say that there is none yet.
                if let (Err(w), Some(_), Some(bases)) = (&mut choice.how, &choice.wanted, self.bases)
                    && w.reason == layers::NO_BASE
                    && let Some(full) = bases.no_room(u64::from(r.vm.memory_mib) << 20)
                {
                    *w = Whole::new(NO_ROOM, format!("{}, and no room for one: {full}", w.detail));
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
            return Err(Whole::new(Layering::DISABLED, "snapshot.layers is false"));
        }
        if self.clones.is_none() {
            return Err(Whole::new("backend", "a build can't restore a server here"));
        }
        layers::refusal(r).map_or(Ok(()), Err)
    }

    /// The bases of the server `key` that a build can use now, or `soon`.
    fn bases_of(&self, key: &Digest, jars: &dyn layers::Jars, soon: bool) -> Result<Vec<Base>> {
        let now = Timestamp::now();
        let base = |m: Manifest| {
            let r = super::recorded_recipe(self.store, &m.fingerprint.recipe_hash).ok()?;
            let is_there = self.clones == Some(CloneFrom::Hot)
                || snapshots::disk_ready(&m)
                || (soon && snapshots::disk_pending(&m));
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
        let mut image_mark = String::new();
        let record = layers::remember(self.store, &key, |record| {
            image_mark = record.image_mark(store::op_id);
            if let Some(Failed { layer, why }) = &layers.failed {
                let error = why.error.bare_message();
                match why.of {
                    Of::Room => {}
                    Of::Base => record.broken(&layer.base.id, error, now),
                    Of::Late { refused } => record.failed(&plugins, &layer.late, &error, refused, now),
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
            let bases = self.bases_of(&key, &jars, true).ok()?;
            layers::choose(&plugins, &record, &bases, now).wanted
        } else {
            layers.wanted
        };
        let late = wanted?;
        let recipe = layers::base_recipe(r, &plugins.files(&late));
        (!record.is_broken(&recipe.recipe_hash().to_string(), now)).then(|| WantedBase {
            recipe,
            without: plugins.names(&late),
            lock: lock.clone(),
            server: key,
            image_mark,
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
        let error = why.error.bare_message();
        let late = plugins.names(&layer.late).join(", ");
        let whole = match why.of {
            Of::Room => return Err(why.error),
            Of::Base => Whole::new(
                "base_failed",
                format!("base {} couldn't be restored: {error}", layer.base.id),
            ),
            Of::Late { refused } => Whole::new(
                if refused { "refused" } else { "load_failed" },
                format!("{late} didn't load into a running server: {error}"),
            ),
        };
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
        let mut subject = self.restore(r, &layer.base.id, timings, progress)?;
        let files = plugins.files(&layer.late);
        let names = plugins.names(&layer.late);
        let mut loaded = Loaded {
            layering: Layering {
                used: true,
                base: Some(layer.base.id.clone()),
                ..Layering::default()
            },
            log_offset: None,
        };
        if !files.is_empty() {
            let vsock = subject.vm.handle().vsock();
            progress(BuildPhase::Boot, format!("loading {} into it", names.join(", ")));
            let t = Instant::now();
            let got = self.load(&vsock, &files)?;
            timings.insert("load_plugins".to_owned(), ms_since(t));
            for p in &got.problems {
                progress(BuildPhase::Boot, format!("late plugins: {p}"));
            }
            if let Some(line) = logged(&vsock, &eff.fail_on_log).map_err(LATE.failed())? {
                let error = PropelError::Internal(format!("the server logged: {line}"));
                return Err(LATE.failed()(error));
            }
            loaded.log_offset = Some(got.log_offset);
            loaded.layering.late = got.plugins.into_iter().map(|p| p.name).collect();
            loaded.layering.problems = got.problems;
        }
        let marks = mark(layers::LAYERING, json!(loaded.layering));
        subject.loaded = Some(loaded);
        self.take(r, fp.clone(), subject, eff, marks, timings, progress)
            .map_err(LATE.failed())
    }

    /// Restores base `id` in the room that a boot of `r` would have.
    fn restore(
        &self,
        r: &ResolvedRecipe,
        id: &str,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> std::result::Result<Subject, Failure> {
        let op = store::op_id();
        let t_critical = Instant::now();
        let mem_bytes = u64::from(r.vm.memory_mib) << 20;
        let (room, copy_room, staged) = self
            .admit_snapshot_vm(&op, mem_bytes, progress)
            .map_err(Of::Room.failed())?;
        progress(BuildPhase::Boot, format!("restoring base {id}"));
        let t = Instant::now();
        let mut m = snapshots::load(self.store, id).map_err(Of::Base.failed())?;
        let image = BakedImage::of(&m).map_err(Of::Base.failed())?;
        // Held until the VM has it open.
        let (memory, _held) = match self.clones {
            Some(CloneFrom::Hot) => {
                let kind = Some(&self.hot_kind);
                let hot = snapshots::pin_hot(self.store, &mut m, kind, self.hot_env, |_| Ok(()), |_| false)
                    .map_err(Of::Base.failed())?;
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
            .map_err(Of::Base.failed())?;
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
            .map_err(LATE.failed())?;
        let abort = || boot::stop_checkpoint("while plugins were loaded");
        late_plugins::load(vsock, &files, LOAD_TIMEOUT, abort).map_err(|e| Failure {
            of: Of::Late {
                refused: e.is_refusal(),
            },
            error: e.error,
        })
    }

    /// Makes a base that a build wanted, unless it is there by now. Whoever calls this has seen to it that
    /// the store has room for one more.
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
        let (record, now) = (layers::remembered(self.store, &want.server), Timestamp::now());
        let is_it = |b: &Base| b.recipe_hash == hash && !record.is_broken(&b.id, now);
        if self.bases_of(&want.server, &jars, true)?.iter().any(is_it) {
            return Ok(None);
        }
        self.record_recipe(r, &want.lock)?;
        let eff = Effective {
            name: None,
            max_age_s: r.snapshot.max_age_s,
            store: propel_proto::api::Store::Disk,
            fail_on_log: regex::RegexSet::empty(),
            layers: false,
        };
        let mut timings = BTreeMap::new();
        let mut make = || {
            let (image, _) = self.image(r, Some(&want.image_mark), &mut timings, progress)?;
            boot::stop_checkpoint("before the snapshot boot")?;
            let subject = self.boot(r, &image, &eff.fail_on_log, &mut timings, progress)?;
            let marks = mark(layers::BASE_WITHOUT, json!(want.without));
            let fp = fingerprint(r, self.host);
            self.take(r, fp, subject, &eff, marks, &mut timings, progress)
        };
        match make() {
            Ok((m, _)) => Ok(Some(m)),
            Err(e) => {
                // A server that doesn't start without these plugins never does.
                if !boot::stop_requested() && e.code() != ErrorCode::CapacityExhausted {
                    layers::remember(self.store, &want.server, |record| {
                        record.broken(&hash.to_string(), e.to_string(), Timestamp::now());
                    })?;
                }
                Err(e)
            }
        }
    }

    /// The server image of the recipe that `m` was built from, with every plugin in it: `m`'s own, or
    /// for a layered snapshot one that is made now, unless it was before.
    pub fn own_image(
        &self,
        m: &Manifest,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(std::path::PathBuf, ImageMeta)> {
        let image = if layers::is_layered(m) {
            let r = super::recorded_recipe(self.store, &m.fingerprint.recipe_hash)?;
            self.image(&r, None, &mut BTreeMap::new(), progress)?.0
        } else {
            BakedImage::of(m)?
        };
        Ok((image.path, image.meta))
    }
}

/// The first line that the server at `vsock` logged and one of `patterns` matches.
fn logged(vsock: &Path, patterns: &regex::RegexSet) -> Result<Option<String>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let (mut ctl, _) = Control::connect(vsock, super::CONTROL_TIMEOUT)?;
    let mut found = None;
    ctl.drain_logs(0, super::CONTROL_TIMEOUT, |l| {
        let line = crate::console::strip_ansi(&l.text);
        if found.is_none() && patterns.is_match(&line) {
            found = Some(line);
        }
        Ok(())
    })?;
    Ok(found)
}
