//! A snapshot made of a base: restored, given the plugins that changed, and made a snapshot again. Which
//! plugins those are, and which base there is for them, is [`crate::layers`]' to say.
//!
//! - **The snapshot is the one that a whole build would have made, or the build goes whole and says why.**
//!   So the late plugins go through all that they would there: the recipe's warmup, a player's visit, the
//!   ticks and the save after it, and the settle ([`Builder::warm`]). Those that have work running then are waited
//!   for ([`Builder::await_work`]), unless a build before did so in vain. After that the server is looked at. The
//!   agent in it says what it saw ([`late_plugins::Loaded`]); that a plugin wanted a network, which only a bake would
//!   have given it, is in the log ([`misses_network`]); and no plugin may be off. Nor may one in a base
//!   ([`Builder::make_base`]). Which are off after a start, and which of them gets a command that others have too
//!   ([`look_at_base`], [`look_at_commands`], [`look_for_commands`]), each whole build asks its server
//!   ([`Builder::see_how_they_ran`]), and only a whole one: a server that was made of another says nothing of starts.
//! - What `--fail-on-log` looks for it looks for in the lines that a start has before it is ready: those of the
//!   base's start, and those of the late plugins' loading.
//! - **No build is lost to this, and none is slower for its want of a base.** Whatever goes wrong here,
//!   the build goes on whole and its result is that one's, an error too. The exceptions are a cancel, and
//!   a want of room, be it that the kernel ended the VM for it ([`crate::oom`]): a whole build needs as much. A
//!   base is made afterwards ([`Builder::make_base`]), when the caller has their snapshot.
//! - **What is there is the recipe's**: its fingerprint, its recorded recipe, its warmup lines and settle
//!   after the plugins came. Only the server image is the base's, as the guest has it open: whoever wants a
//!   server directory with every plugin makes the recipe's own ([`Builder::own_image`]).
//! - What failed is remembered once the whole build has succeeded, so it isn't tried in every build. Whose
//!   fault it was ([`Of`]) says what isn't tried again: nothing at all, if it was the host's
//!   ([`is_the_hosts`]), nor what a whole build had wrong as well; that base alone, if its memory can't be
//!   read any more ([`crate::vm::RunningVm::lost`]). `--force` forgets it.
//! - **A server that no player can join isn't built whole for that each time.** If a visit fails here, the build goes
//!   whole, as a late plugin may be behind it. If the whole build's fails too, it is no matter of layers
//!   ([`Of::Visit`]), and for a while the builds after it that load plugins into a base do without
//!   ([`Record::unvisited`]): they try, and go on if the server turns the player away at once. If it cost more than
//!   that, they don't even try.

use super::warmup_join::{self, Miss};
use super::{
    BakedImage, Builder, Effective, ImageKind, ImageMeta, Keep, SNAPSHOT_VM, Subject, Visit, fingerprint,
    ms_since,
};
use crate::boot;
use crate::digest::{Digest, Sha256Hex};
use crate::fsx::RemoveOnDrop;
use crate::jar::uses::{self, Uses};
use crate::jar::{PluginInfo, plugin_key};
use crate::late_plugins::{self, PluginFile};
use crate::layers::{self, Base, BaseOf, Fault, Layer, Plugins, Ran, Reason, Record, Whole};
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
use propel_proto::plugins::Shared;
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

/// What a bake wouldn't have had either: a service on the machine itself, and what says no as it is asked.
static NOT_THERE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)\bconnection refused\b|\blocalhost\b|\b127(\.\d{1,3}){3}\b|(^|[^0-9a-f:])::1\b|\b(0:){7}1\b",
    )
    .expect("a constant pattern")
});

/// Whether somebody looked for a network that a bake would have, says this line of the log.
fn misses_network(line: &str) -> bool {
    OFFLINE.is_match(line) && !SERVERS_OWN.is_match(line) && !NOT_THERE.is_match(line)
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
    /// [`BaseOf::at_ready`].
    at_ready: bool,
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
    /// The server lacked memory before that, and got through it.
    has_lacked: bool,
    /// The plugins, by their keys, whose work was waited for in vain ([`Builder::await_work`]), and those whose work
    /// nobody waits for ([`Record::is_endless`]).
    in_vain: BTreeSet<String>,
    endless: BTreeSet<String>,
}

/// How long a server runs with a late plugin at least, before it is looked at and becomes a snapshot: as long
/// as one that no player visits settles after its start. What a plugin has put off until a moment later, and
/// what it asked of a network or a database, is done by then or is in the log.
const RUNS_FOR: Duration = Duration::from_millis(if cfg!(test) {
    50
} else {
    crate::recipe::SETTLE_UNVISITED.as_millis()
});
/// How long after the load a late plugin may have work running that the snapshot waits for: as long as the server of
/// a whole build runs at least, with its visit. In tests it is long enough for a disk that stands still for a second.
const WORKS_FOR: Duration = Duration::from_millis(if cfg!(test) { 2_000 } else { 10_000 });
/// For how long a build has to have seen it at work itself before that counts as having no end. What came before, such
/// as a long warmup, may have left it no more than one look.
const WAITS_FOR: Duration = Duration::from_millis(if cfg!(test) { 150 } else { 3_000 });
/// How often it is asked.
const WORK_POLL: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 200 });
/// How much of [`RUNS_FOR`] is left for the time that the guest's garbage collection takes ([`Builder::prep`]).
const FOR_PREP: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 500 });

/// How long the garbage collection of a server that was a base may take. It takes less than a second, but
/// minutes where KVM is nested and the host had no 2 MiB pages free for the restore ([`crate::thp`]). A start is
/// quicker then. And after a minute without a tick Paper's watchdog takes a server for dead and stops it, which
/// would go on in every server that is started from the snapshot.
const PREP_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 10 });
/// How long that of a base may take, which has the least of the host's CPUs: half of what the watchdog allows.
const BASE_PREP_WITHIN: Duration = Duration::from_secs(30);

impl Loaded {
    /// What is left of [`RUNS_FOR`].
    fn has_to_run_for(&self) -> Duration {
        match self.log_offset {
            Some(_) => RUNS_FOR.saturating_sub(self.enabled.elapsed()),
            None => Duration::ZERO,
        }
    }

    /// How much of it comes before [`Builder::prep`].
    pub(super) fn has_to_settle_for(&self) -> Duration {
        self.has_to_run_for().saturating_sub(FOR_PREP)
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
    /// How the plugins ran in the server that started with them, if anybody has looked.
    ran: Option<Ran>,
    /// Why the server takes no plugins once it runs, if it says so.
    unable: Option<String>,
    has_plugins: bool,
    /// What became of the player's visit to the server that the snapshot is of.
    pub(super) visit: Visit,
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
    /// All that is wrong is a line that this build looks for ([`super::BuildOptions::fail_on_log`]).
    is_in_the_log: bool,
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
    Recipe,
    /// The server's, whatever its base has.
    Server,
    /// That of the late plugins, or of the one that is named.
    Late(Fault, Option<String>),
    /// The same, whichever version it is, but only beside the others that are named: the two want the same.
    Between(Box<(Option<String>, Vec<String>)>),
    /// Nobody's, if a player can't join the server that starts now either. Else it is as [`Of::Late`] of all.
    Visit { is_costly: bool },
    /// Nobody's, if the server that starts now shares that command as well. Else it is as [`Of::Late`] of this
    /// version: the next build would see no more than this one.
    Unseen(Box<(Shared, Option<String>)>),
    /// Nobody's, if the server that starts now says no more of that command of the late plugin that is named: its new
    /// version doesn't have it. Else it is as [`Of::Late`] of that one, whatever its version: something in the base
    /// takes the command after each start, and every build would come this far in vain.
    Missed(Box<(Shared, String)>),
}

impl Of {
    /// Whether a lack of memory is behind `e`, which would be this one's doing. `had_lacked`: the server got through
    /// one with the plugins in it, before the step that failed. What a plugin fails with after that is its own, unless
    /// that step only took long.
    fn is_for_memory(&self, e: &PropelError, had_lacked: bool) -> bool {
        let is_over = had_lacked && matches!(self, Of::Late(..) | Of::Visit { .. });
        boot::lacked_memory(e) && (!is_over || boot::ended_for_memory(e) || boot::took_too_long(e))
    }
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
        Failure {
            error,
            reason,
            of,
            is_in_the_log: false,
        }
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

    /// The warmup lines or the visit failed.
    fn warmup(error: PropelError) -> Failure {
        if is_the_hosts(&error) {
            return Failure::snapshot(error);
        }
        Failure::new(Reason::WarmupFailed, Of::Late(Fault::Failed, None), error)
    }

    /// A player couldn't join the server, which had got some plugins.
    fn visit(miss: Miss) -> Failure {
        let is_costly = !miss.is_clean;
        Failure::new(Reason::WarmupFailed, Of::Visit { is_costly }, miss.error)
    }

    /// The server lacked memory. It is nobody's plugin that did it, and another base of the recipe would have no
    /// more.
    fn memory(error: PropelError) -> Failure {
        Failure::new(Reason::ShortOfMemory, Of::Recipe, error)
    }

    /// What the console of the `subject`'s VM says of it: that its server has ended, or lacked memory before.
    fn explained(self, subject: &Subject) -> Failure {
        let is_seen = matches!(
            self.reason,
            Reason::NeedsStart | Reason::NeedsBake | Reason::Refused | Reason::ServerType
        );
        if is_seen || self.is_in_the_log {
            return self;
        }
        let was = self.error.code();
        let error = match self.reason {
            // It says itself that the server exited.
            Reason::LoadFailed => boot::explained_exit(self.error, &subject.vm.handle().dir),
            _ => subject.explained(self.error),
        };
        let has_late = subject.loaded.as_ref().is_some_and(|l| l.log_offset.is_some());
        let has_ended = was != ErrorCode::BootFailed && error.code() == ErrorCode::BootFailed;
        let had_lacked = subject.loaded.as_ref().is_some_and(|l| l.has_lacked);
        let why = if has_ended && has_late {
            // Of what the plugins did, whoever noticed.
            Failure::warmup(error)
        } else {
            Failure { error, ..self }
        };
        if why.of.is_for_memory(&why.error, had_lacked) {
            Failure::memory(why.error)
        } else {
            why
        }
    }

    /// `what` was seen, which isn't an error of anybody's.
    fn seen(reason: Reason, of: Of, what: String) -> Failure {
        Failure::new(reason, of, PropelError::Internal(what))
    }

    /// The server logged `line`, which this build looks for.
    fn logged(reason: Reason, of: Of, line: &LogLine) -> Failure {
        Failure {
            is_in_the_log: true,
            ..Failure::seen(reason, of, format!("the server logged: {}", line.text))
        }
    }

    fn not_loaded(e: late_plugins::LoadError) -> Failure {
        let is_unable = matches!(e.error, PropelError::EnvUnsupported { .. });
        let (reason, of) = if e.is_refusal() {
            // It has no room for these: the next version may be smaller.
            let fault = if is_unable { Fault::Failed } else { Fault::Unfit };
            (Reason::Refused, Of::Late(fault, e.plugin))
        } else if is_unable {
            (Reason::ServerType, Of::Server)
        } else if e.is_lost {
            (Reason::LoadFailed, Of::Host)
        } else if e.changed {
            let fault = if e.theirs { Fault::Failed } else { Fault::Unfit };
            (Reason::LoadFailed, Of::Late(fault, e.plugin))
        } else if is_the_hosts(&e.error) {
            (Reason::BaseFailed, Of::Host)
        } else {
            (Reason::BaseFailed, Of::Recipe)
        };
        // What it says is the end of a sentence, not a request's answer.
        let error = match e.error {
            PropelError::InvalidArgument(why)
            | PropelError::PluginLoadFailed { message: why, .. }
            | PropelError::EnvUnsupported { message: why, .. } => PropelError::Internal(why),
            e => e,
        };
        Failure::new(reason, of, error)
    }

    /// What a user reads of it, who needn't know what a base is. `late`: the names of the plugins that it got.
    fn detail(&self, late: &[String]) -> String {
        let error = warmup_join::without_the_fix(&self.error);
        match (self.reason, &self.of) {
            (Reason::NeedsStart | Reason::NeedsBake, _) => error,
            (Reason::ServerType, _) => layers::takes_none(&error),
            (Reason::LoadFailed | Reason::Refused, Of::Late(_, Some(plugin))) => {
                format!("{plugin} didn't load into a running server: {error}")
            }
            (Reason::LoadFailed | Reason::Refused, _) => {
                format!("{} didn't load into a running server: {error}", late.join(", "))
            }
            (Reason::WarmupFailed, _) => format!(
                "the warmup failed in a running server that had just got {}: {error}",
                late.join(", ")
            ),
            (Reason::ShortOfMemory, _) => {
                let more = if late.is_empty() {
                    "more"
                } else {
                    &*late.join(", ")
                };
                format!("a running server has too little memory for {more}: {error}")
            }
            (Reason::SnapshotFailed, _) if late.is_empty() => {
                format!("no snapshot could be made of a server that was restored from one: {error}")
            }
            (Reason::SnapshotFailed, _) => format!(
                "no snapshot could be made of a server that got {} while it ran: {error}",
                late.join(", ")
            ),
            _ if late.is_empty() => format!("the snapshot with all plugins can't be used: {error}"),
            _ => format!("the snapshot without {} can't be used: {error}", late.join(", ")),
        }
    }
}

/// [`layers::Jars`] from a store and what the recipe was resolved to.
struct StoreJars<'a> {
    store: &'a Store,
    lock: &'a Lock,
    /// Whether it matters whom their code asks for: not in a build that is whole anyway.
    reads_code: bool,
}

impl layers::Jars for StoreJars<'_> {
    fn info(&self, jar: &Sha256Hex) -> std::result::Result<PluginInfo, String> {
        crate::jar::plugin_info(&self.store.blob(jar))
    }
    /// Read once: a jar with thousands of classes takes a tenth of a second.
    fn uses(&self, jar: &Sha256Hex) -> std::result::Result<Uses, String> {
        if !self.reads_code {
            return Ok(Uses::default());
        }
        let known = self.store.jar_uses(jar);
        let read = std::fs::read(&known).ok();
        if let Some(uses) = read.and_then(|b| serde_json::from_slice(&b).ok()) {
            return Ok(uses);
        }
        let uses::Scan { uses, missed } = uses::uses(&self.store.blob(jar), &boot::stop_requested)?;
        if let Some(missed) = missed {
            crate::logln!("layers: whom the code of {jar} asks for is only known in part: {missed}");
        }
        if let Err(e) = crate::fsx::write_json_volatile(&known, &uses, 0o644) {
            crate::logln!("layers: {e}");
        }
        Ok(uses)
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
    /// `server`: whose plugins these are, if a store is to remember them.
    fn whole(why: Whole, r: &ResolvedRecipe, server: Option<Server>) -> Layers {
        Layers {
            server,
            how: Err(why),
            wanted: None,
            failed: None,
            ran: None,
            unable: None,
            visit: Visit::None,
            has_plugins: r.artifacts.iter().any(|a| a.is_plugin_jar()),
        }
    }

    /// What the snapshot of `r` says that was built whole because `snapshot.layers` is false.
    pub(super) fn disabled(r: &ResolvedRecipe) -> Map<String, Value> {
        Layers::whole(Whole::disabled(), r, None).marks()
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

/// Has `m` say that a base `without` these is made next ([`Layering::next_late`]).
fn says_next(m: &mut Manifest, without: &[String]) {
    if let Some(mut l) = layers::layering(m) {
        l.next_late = without.to_vec();
        m.extra.extend(mark(layers::LAYERING, json!(l)));
    }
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
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Layers> {
        let t = Instant::now();
        let layers = match self.why_whole(r, eff) {
            None => self.choose(r, lock, eff, anew, progress)?,
            Some(why) => {
                self.make_way(&|_| false, progress)?;
                let is_disabled = why.reason == Reason::Disabled && self.clones.is_some();
                let server = is_disabled.then(|| self.server(r, lock, Record::default()));
                Layers::whole(why, r, server.and_then(std::result::Result::ok))
            }
        };
        timings.insert("layers".to_owned(), ms_since(t));
        if let Some(why) = layers.says() {
            progress(BuildPhase::Resolve, format!("whole build: {why}"));
        }
        Ok(layers)
    }

    /// The server of `r`, of which `record` is remembered.
    fn server(&self, r: &ResolvedRecipe, lock: &Lock, record: Record) -> std::result::Result<Server, Whole> {
        let jars = StoreJars {
            store: self.store,
            lock,
            reads_code: record.builds > 0,
        };
        Ok(Server {
            key: layers::server_key(r),
            plugins: Plugins::of(r, &jars)?,
            record,
        })
    }

    /// [`Builder::layers`] of a recipe that may be layered.
    fn choose(
        &self,
        r: &ResolvedRecipe,
        lock: &Lock,
        eff: &Effective,
        anew: bool,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Layers> {
        let (key, assets) = (layers::server_key(r), &self.host.assets_hash);
        let mut record = if anew {
            layers::remember(self.store, &key, assets, Record::forget_trouble)?
        } else {
            layers::remembered(self.store, &key, assets)
        };
        record.look_for(looks_for(eff));
        let Server { plugins, record, .. } = match self.server(r, lock, record) {
            Ok(server) => server,
            Err(why) => {
                self.make_way(&|_| false, progress)?;
                return Ok(Layers::whole(why, r, None));
            }
        };
        let now = Timestamp::now();
        let at_ready = layers::is_taken_at_ready(r);
        // There is none of a server that was never built.
        let bases = || match record.builds {
            0 => Ok(Vec::new()),
            _ => self.bases_of(&key, at_ready, lock),
        };
        let choose = |bases: &[Base]| layers::choose(&plugins, &record, bases, now);
        let mut choice = choose(&bases()?);
        let fits = |base: &WantedBase| {
            let as_if_there = Base {
                id: String::new(),
                recipe_hash: base.recipe.recipe_hash(),
                plugins: base.plugins.clone(),
                shared: Vec::new(),
            };
            choice.how.is_err()
                && (&base.server, base.at_ready) == (&key, at_ready)
                && choose(&[as_if_there]).how.is_ok()
        };
        if self.make_way(&fits, progress)? {
            choice = choose(&bases()?);
        }
        // Else every build would say that there is none yet.
        if let (Err(w), Some(late)) = (&mut choice.how, &choice.wanted)
            && w.reason == Reason::NoBase
        {
            let base = layers::base_recipe(r, &plugins.files(late)).recipe_hash();
            if let Some(why) = record.is_broken(&base.to_string(), now) {
                let without = plugins.names(late).join(", ");
                let detail = format!("there is no snapshot without {without}: {why}");
                *w = Whole::new(Reason::BaseNotMade, detail);
            } else if let Some(full) = self.no_room_for_a_base(r) {
                *w = Whole::new(
                    Reason::NoRoom,
                    format!("{}, and no room for one: {full}", w.detail),
                );
            }
        }
        Ok(Layers {
            has_plugins: !plugins.is_empty(),
            server: Some(Server { key, plugins, record }),
            how: choice.how,
            wanted: choice.wanted,
            failed: None,
            ran: None,
            unable: None,
            visit: Visit::None,
        })
    }

    /// [`Bases::no_room`] for one of `r`.
    fn no_room_for_a_base(&self, r: &ResolvedRecipe) -> Option<&'static str> {
        self.bases?.no_room(u64::from(r.vm.memory_mib) << 20)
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

    /// Why no build of `r` is layered here.
    fn why_whole(&self, r: &ResolvedRecipe, eff: &Effective) -> Option<Whole> {
        if !eff.layers {
            return Some(Whole::disabled());
        }
        if self.clones.is_none() {
            return Some(Whole::new(Reason::Backend, "a build can't restore a server here"));
        }
        layers::refusal(r)
    }

    /// The bases of the server `key` that a build can use, for recipes with a base like that
    /// ([`BaseOf::at_ready`]). One that lost a file isn't there: another one takes its place.
    fn bases_of(&self, key: &Digest, at_ready: bool, lock: &Lock) -> Result<Vec<Base>> {
        let jars = StoreJars {
            store: self.store,
            lock,
            reads_code: true,
        };
        let now = Timestamp::now();
        let is_such =
            |m: &Manifest| BaseOf::read(m).is_some_and(|b| b.server == *key && b.at_ready == at_ready);
        let base = |m: Manifest| {
            let r = super::recorded_recipe(self.store, &m.fingerprint.recipe_hash).ok()?;
            Some(Base {
                recipe_hash: m.fingerprint.recipe_hash,
                plugins: Plugins::of(&r, &jars).ok()?,
                shared: BaseOf::read(&m)?.shared,
                id: m.id,
            })
        };
        Ok(snapshots::list(self.store)?
            .into_iter()
            .filter_map(snapshots::Entry::ok)
            .filter(|m| is_such(m) && m.state == SnapshotState::Ready && self.is_whole(m))
            .filter(|m| crate::eligibility::check(m, self.host, now, &super::FsProbe).is_eligible())
            .filter_map(base)
            .collect())
    }

    /// Whether the base `m` has all that a build restores it from, besides its images.
    fn is_whole(&self, m: &Manifest) -> bool {
        let dir = self.store.snapshot_dir(&m.id);
        let is_there = |f: &&str| dir.join(f).is_file();
        let chunks = [store::MEM_CHUNKS, store::MEM_INDEX];
        is_there(&store::VMSTATE)
            && (self.clones == Some(CloneFrom::Hot)
                || (snapshots::disk_ready(m) && chunks.iter().all(is_there)))
    }

    /// Notes how the plugins run in the subject's server, which has been warmed up, if that says so.
    pub(super) fn see_how_they_ran(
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
            Ok(l) => {
                layers.ran = Some(Ran {
                    off: plugins.off(&l.plugins),
                    shared: l.shared,
                });
            }
            Err(e) => {
                crate::logln!("layers: how the plugins run after a start isn't known: {e}");
                layers.unable = takes_none(e).ok();
            }
        }
        timings.insert("checks".to_owned(), ms_since(t));
    }

    /// The build of `r` has succeeded, as `layers` says, with the snapshot `m`: remembers that, and what went
    /// wrong on the way. `m` then says what base comes next.
    pub(super) fn built(
        &self,
        layers: Layers,
        r: &ResolvedRecipe,
        lock: &Lock,
        eff: &Effective,
        m: &mut Manifest,
    ) -> Option<Wish> {
        let Server { key, plugins, .. } = layers.server?;
        let (now, ran) = (Timestamp::now(), layers.ran.as_ref());
        let record = layers::remember(self.store, &key, &self.host.assets_hash, |record| {
            record.look_for(looks_for(eff));
            if let Some(Failed { layer, why }) = &layers.failed {
                let (error, in_the_log) = (&warmup_join::without_the_fix(&why.error), why.is_in_the_log);
                let off = ran.map(|r| &r.off);
                let blame =
                    |record: &mut Record, whose: Option<&str>, beside: &[String], what: &str, fault| {
                        let late = &layer.late;
                        record.failed(&plugins, late, whose, beside, what, fault, in_the_log, off, now);
                    };
                match &why.of {
                    Of::Room | Of::Host => {}
                    Of::Base => record.broken(&layer.base.id, error, in_the_log, now),
                    Of::Recipe => {
                        record.broken(&layer.base.recipe_hash.to_string(), error, in_the_log, now);
                    }
                    Of::Server => record.takes_none(error, now),
                    Of::Late(fault, whose) => blame(record, whose.as_deref(), &[], error, *fault),
                    Of::Between(it) => blame(record, it.0.as_deref(), &it.1, error, Fault::Unfit),
                    Of::Visit { .. } if matches!(layers.visit, Visit::Failed(_)) => {}
                    Of::Visit { .. } => blame(record, None, &[], error, Fault::Failed),
                    Of::Unseen(it) => {
                        let (shared, whose) = &**it;
                        if ran.is_some_and(|r| r.gave(shared).is_none()) {
                            let error = format!(
                                "no start has the command /{} of {} as a running server has it then",
                                shared.command,
                                all_of(shared)
                            );
                            blame(record, whose.as_deref(), &names(shared), &error, Fault::Failed);
                        }
                    }
                    Of::Missed(it) => {
                        let (shared, whose) = &**it;
                        let is_it = |s: &Shared| s.command == shared.command && s.of.contains_key(whose);
                        if ran.is_some_and(|r| r.shared.iter().any(is_it)) {
                            blame(record, Some(whose), &names(shared), error, Fault::Unfit);
                        }
                    }
                }
            } else if let Ok(layer) = &layers.how {
                record.loaded(&plugins, &layer.late);
            }
            if let Some(why) = &layers.unable {
                record.takes_none(why, now);
            }
            let failed = layers.failed.as_ref().map(|f| &f.why.of);
            let is_whole = failed.is_some() || layers.how.is_err();
            match &layers.visit {
                Visit::Made => record.visited(is_whole, now),
                Visit::Failed(miss) if is_whole => {
                    let cost_here = matches!(failed, Some(Of::Visit { is_costly: true }));
                    record.unvisited(&miss.why, !miss.is_clean || cost_here, now);
                }
                Visit::Failed(_) | Visit::None => {}
            }
            record.built(&plugins, ran, now);
        });
        let record = record
            .inspect_err(|e| crate::logln!("propel-engine serve: layers: {e}"))
            .ok()?;
        let at_ready = layers::is_taken_at_ready(r);
        let wanted = if layers.failed.is_some() {
            // Another one than before: with the plugin in it that didn't load, or in place of one that is
            // broken.
            let bases = self.bases_of(&key, at_ready, lock).ok()?;
            layers::choose(&plugins, &record, &bases, now).wanted
        } else {
            layers.wanted
        };
        // What this build has shown may rule out any.
        let wanted = wanted.filter(|_| record.refusal(&plugins, now).is_none());
        let base = wanted.map(|late| WantedBase {
            recipe: layers::base_recipe(r, &plugins.files(&late)),
            without: plugins.names(&late),
            plugins: plugins.without(&late),
            line_up: plugins.line_up(),
            lock: lock.clone(),
            server: key,
            at_ready,
        });
        let is_sound = |b: &WantedBase| {
            let hash = b.recipe.recipe_hash().to_string();
            record.is_broken(&hash, now).is_none()
        };
        let base = base.filter(is_sound);
        // Without room it is made when there is some, whenever that is.
        let has_room = || {
            !matches!(&layers.how, Err(w) if w.reason == Reason::NoRoom)
                && self.no_room_for_a_base(r).is_none()
        };
        if let Some(base) = base.as_ref().filter(|_| has_room()) {
            match snapshots::amend(self.store, &m.id, |m| says_next(m, &base.without)) {
                Ok(amended) => *m = amended,
                Err(e) => crate::logln!("layers: {} doesn't say which base comes next: {e}", m.id),
            }
        }
        Some(Wish {
            base,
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
            Ok((m, disk, visit)) => {
                layers.visit = visit;
                *timings = own;
                snapshots::mark_restored(self.store, &layer.base.id);
                return Ok(Some((m, disk)));
            }
            Err(why) => why,
        };
        boot::stop_checkpoint("while the plugins were loaded into a base")?;
        // A host whose memory ran out has none for a whole build either, and nobody else has a part in that.
        if matches!(why.of, Of::Room) || self.hv.out_of_memory() {
            return Err(why.error);
        }
        let whole = Whole::new(why.reason, why.detail(&server.plugins.names(&layer.late)));
        if whole.reason.is_worth_saying() {
            progress(BuildPhase::Boot, format!("whole build: {}", whole.detail));
        }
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
    ) -> std::result::Result<(Manifest, Option<DiskReport>, Visit), Failure> {
        look_at_base(server, layer)?;
        let mut subject = self.restore(r, eff, &layer.base.id, timings, progress)?;
        // Once its memory can't be read any more, its guest answers nobody, and no plugin has a part in that.
        let lost = subject.vm.lost();
        let done = boot::with_cancel(lost.clone(), || {
            self.bring_up_to_date(r, eff, server, layer, &mut subject, timings, progress)
        });
        let (marks, visit) = done.map_err(|why| match subject.vm.memory_failure() {
            Some(e) => Failure::base(e),
            None => why.explained(&subject),
        })?;
        let taken = self.take(r, fp.clone(), subject, eff, marks, timings, progress);
        let (m, disk) = taken.map_err(|e| match e.code() {
            ErrorCode::GuestCrashed if lost.load(Ordering::SeqCst) => Failure::base(e),
            _ if boot::lacked_memory(&e) => Failure::memory(e),
            _ => Failure::snapshot(e),
        })?;
        Ok((m, disk, visit))
    }

    /// Makes the server of a base, just restored, the one that `r` describes: what the snapshot's manifest says
    /// of that, and whether a player joined it.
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
    ) -> std::result::Result<(Map<String, Value>, Visit), Failure> {
        let vsock = subject.vm.handle().vsock();
        // A base is made without anybody's `--fail-on-log`.
        let patterns = &eff.fail_on_log;
        if !patterns.is_empty() {
            let m = snapshots::load(self.store, &layer.base.id).map_err(Failure::base)?;
            let ready = BaseOf::read(&m).map_or(0, |b| b.log_ready);
            let lines = logged(&vsock, 0..ready).map_err(Failure::snapshot)?;
            if let Some(line) = lines.iter().find(|l| patterns.is_match(&l.text)) {
                return Err(Failure::logged(Reason::BaseFailed, Of::Recipe, line));
            }
        }
        let mut loaded = Loaded {
            layering: Layering {
                used: true,
                base: Some(layer.base.id.clone()),
                ..Layering::default()
            },
            log_offset: None,
            enabled: Instant::now(),
            has_lacked: false,
            in_vain: BTreeSet::new(),
            endless: BTreeSet::new(),
        };
        // None are late if the recipe only lost some.
        if !layer.late.is_empty() {
            self.load(&vsock, server, layer, &mut loaded, timings, progress)?;
            loaded.has_lacked = boot::has_lacked(&subject.vm.handle().dir);
        }
        let from = loaded.log_offset;
        if let Some(from) = from.filter(|_| !patterns.is_empty()) {
            let lines = logged(&vsock, from..u64::MAX).map_err(Failure::snapshot)?;
            if let Some(line) = lines.iter().find(|l| patterns.is_match(&l.text)) {
                let of = Of::Late(Fault::Failed, None);
                return Err(Failure::logged(Reason::LoadFailed, of, line));
            }
        }
        subject.loaded = Some(loaded);
        // What the late plugins do counts, and so does what the server does with them.
        let of_plugins = if from.is_some() {
            Failure::warmup
        } else {
            Failure::snapshot
        };
        let now = Timestamp::now();
        let without = server.record.no_visit(r, now);
        let visit = self
            .warm(r, subject, without, timings, progress)
            .map_err(of_plugins)?;
        let visit = match visit {
            Visit::Failed(miss) if !(miss.is_clean && server.record.is_unvisited(now)) => {
                return Err(if from.is_some() {
                    Failure::visit(miss)
                } else {
                    Failure::snapshot(miss.error)
                });
            }
            visit => visit,
        };
        let is_missed = without.is_some() || matches!(visit, Visit::Failed(_));
        self.settle(r, subject, is_missed, timings, progress)
            .map_err(of_plugins)?;
        if let Some(loaded) = subject.loaded.as_mut().filter(|_| from.is_some()) {
            self.await_work(server, layer, &vsock, loaded, timings, progress)
                .map_err(Failure::snapshot)?;
        }
        self.prep(r, subject, PREP_WITHIN, timings, progress)
            .map_err(Failure::snapshot)?;
        let rest = subject
            .loaded
            .as_ref()
            .map_or(Duration::ZERO, Loaded::has_to_run_for);
        super::sleep_checked(rest).map_err(Failure::snapshot)?;
        *timings.entry("settle".to_owned()).or_default() += boot::ms(rest);
        let t = Instant::now();
        if let Some(from) = from {
            look_at_log(r, server, layer, &vsock, from)?;
        }
        let at_work = self.look_at_plugins(server, layer, &vsock)?;
        timings.insert("checks".to_owned(), ms_since(t));
        if let Some(loaded) = &mut subject.loaded {
            self.note_work(server, layer, &at_work, loaded, progress);
        }
        let layering = subject.loaded.as_ref().map(|l| &l.layering);
        let mut marks = layering.map_or_else(Map::new, |l| mark(layers::LAYERING, json!(l)));
        marks.extend(super::joined(r, &visit, without, progress));
        Ok((marks, visit))
    }

    /// Waits until no late plugin in the server at `vsock` has work running, which a snapshot would cut in two: each
    /// server made of that would have a dead connection, or half a file. One that never ends is waited for as long as
    /// [`WORKS_FOR`] says, and by the next builds not at all ([`Record::is_endless`]).
    fn await_work(
        &self,
        server: &Server,
        layer: &Layer,
        vsock: &Path,
        loaded: &mut Loaded,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<()> {
        let (t, now, mut is_said) = (Instant::now(), Timestamp::now(), false);
        let is_endless = |k: &&String| server.record.is_endless(&server.plugins, k, now);
        loaded.endless = layer.late.iter().filter(is_endless).cloned().collect();
        // When each was seen at work first.
        let mut since = BTreeMap::new();
        let abort = || boot::stop_checkpoint("while its plugins were at work");
        loop {
            let running = late_plugins::running(vsock, abort)?;
            let mut at_work = late_at_work(&running, layer);
            at_work.retain(|p| !loaded.endless.contains(&plugin_key(p)));
            if at_work.is_empty() {
                break;
            }
            for p in &at_work {
                since.entry(plugin_key(p)).or_insert_with(Instant::now);
            }
            if loaded.enabled.elapsed() >= WORKS_FOR {
                let keys = at_work.iter().map(|p| plugin_key(p));
                loaded.in_vain = keys.filter(|k| since[k].elapsed() >= WAITS_FOR).collect();
                break;
            }
            if !std::mem::replace(&mut is_said, true) {
                let who = at_work.join(", ");
                progress(
                    BuildPhase::Settle,
                    format!("waiting for {who}: it has work running"),
                );
            }
            super::sleep_checked(WORK_POLL)?;
        }
        *timings.entry("settle".to_owned()).or_default() += ms_since(t);
        Ok(())
    }

    /// Says in `loaded` which late plugins, by name, are `at_work` now that the snapshot is made: nobody waited for
    /// them any longer or at all, or they have begun since. That comes before all other problems, as the snapshot may
    /// have half of what they do. Remembers whose work has no end.
    fn note_work(
        &self,
        server: &Server,
        layer: &Layer,
        at_work: &[String],
        loaded: &mut Loaded,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) {
        if !at_work.is_empty() {
            let is_endless = |p: &&String| loaded.endless.contains(&plugin_key(p));
            let endless: Vec<_> = at_work.iter().filter(is_endless).cloned().collect();
            let mut what = format!(
                "{} had work running when the snapshot was made",
                at_work.join(", ")
            );
            if !endless.is_empty() {
                what += &format!(
                    ". Nobody waited for {}, whose work had no end the last time",
                    endless.join(", ")
                );
                loaded.layering.unwaited = endless;
            }
            progress(BuildPhase::Settle, format!("late plugins: {what}"));
            loaded.layering.problems.insert(0, what);
        }
        let now = Timestamp::now();
        let at_work: BTreeSet<_> = at_work.iter().map(|p| plugin_key(p)).collect();
        let is_news = |k: &&String| {
            if at_work.contains(*k) {
                loaded.in_vain.contains(*k)
            } else {
                server.record.was_endless(k)
            }
        };
        let news: Vec<_> = layer.late.iter().filter(is_news).collect();
        if news.is_empty() {
            return;
        }
        let noted = layers::remember(self.store, &server.key, &self.host.assets_hash, |record| {
            for k in news {
                record.work_ends(&server.plugins, k, !at_work.contains(k), now);
            }
        });
        if let Err(e) = noted {
            crate::logln!("layers: {e}");
        }
    }

    /// Whether all plugins run in the server at `vsock`, which has been through all, and the commands that they
    /// share are whose they are after a start. All run in a base, and after a start as far as the last one
    /// showed ([`Record::refusal`]). The names of the late ones that have work running.
    fn look_at_plugins(
        &self,
        server: &Server,
        layer: &Layer,
        vsock: &Path,
    ) -> std::result::Result<Vec<String>, Failure> {
        let plugins = &server.plugins;
        if plugins.is_empty() {
            return Ok(Vec::new());
        }
        let abort = || boot::stop_checkpoint("while its plugins were looked at");
        let running = late_plugins::running(vsock, abort).map_err(Failure::snapshot)?;
        let off = plugins.off(&running.plugins);
        if off.is_empty() {
            look_at_commands(&running, server, layer)?;
            look_for_commands(&running, server, layer)?;
            return Ok(late_at_work(&running, layer));
        }
        let what = format!("{} was off before the snapshot", plugins.names(&off).join(", "));
        let late = plugins.names(&off.intersection(&layer.late).cloned().collect());
        let (reason, of) = if layer.late.is_empty() {
            (Reason::BaseFailed, Of::Base)
        } else if late.is_empty() {
            (Reason::LoadFailed, Of::Late(Fault::Unfit, None))
        } else {
            (
                Reason::LoadFailed,
                Of::Late(Fault::Failed, late.into_iter().next()),
            )
        };
        Err(Failure::seen(reason, of, what))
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
                // By this build's own admission, by the daemon's look at the disk, or by somebody's request.
                Failure::seen(Reason::NoRoom, Of::Host, "it was removed meanwhile".to_owned())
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
                is_silent: m.guest.up_by_line.is_some(),
                started: self.fills(room.as_ref()),
            })
            .map_err(Failure::base)?;
        timings.insert("restore".to_owned(), ms_since(t));
        // The next build's server has that loaded ahead: 0.2 s less on 4 CPUs. (With the rest of the memory as
        // well it was no faster, neither on 4 nor on 2.) Nobody removes the base while this one holds it.
        if let Some(first) = vm.first() {
            snapshots::keep_first(self.store, id, first);
        }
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
            joined_before: Vec::new(),
        };
        Ok(self.stage_ahead(subject, mem_bytes, eff.keep))
    }

    /// Loads the late plugins into the server at `vsock`, and says in `loaded` how it went.
    fn load(
        &self,
        vsock: &Path,
        server: &Server,
        layer: &Layer,
        loaded: &mut Loaded,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> std::result::Result<(), Failure> {
        let (plugins, late) = (&server.plugins, &layer.late);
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
        let got = late_plugins::load(
            vsock,
            late_plugins::Server::InABuild,
            &files,
            PLUGINS_TIMEOUT,
            abort,
        );
        let got = got.map_err(Failure::not_loaded)?;
        loaded.enabled = Instant::now();
        timings.insert("load_plugins".to_owned(), ms_since(t));

        let mut problems = got.problems.clone();
        problems.extend(plugins.undeclared(late));
        for p in &problems {
            progress(BuildPhase::Boot, format!("late plugins: {p}"));
        }
        loaded.layering.problems = problems;
        if !got.off.is_empty() {
            let what = format!("{} doesn't run in it any more", got.off.join(", "));
            return Err(Failure::seen(Reason::BaseFailed, Of::Base, what));
        }
        look_at_commands(&got, server, layer)?;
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
    /// Of its plugins none may be off: it would stay off in whatever is made of the base. One that ran after a
    /// start with every plugin needs one that the base is without, whatever it says of itself. This is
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
        let assets = &self.host.assets_hash;
        let record = layers::remembered(self.store, &want.server, assets);
        let now = Timestamp::now();
        let is_it = |b: &Base| b.recipe_hash == hash && record.is_sound(b, now);
        let there = self.bases_of(&want.server, want.at_ready, &want.lock)?;
        if there.iter().any(is_it) {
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
        // Those that ran beside the others, whether nobody knows that of one, and why the server says nothing.
        let (mut need, mut is_unknown, mut unable) = (BTreeSet::new(), false, None);
        let mut make = || {
            let (image, _) = self.image(r, true, &mut timings, progress)?;
            boot::stop_checkpoint("before the snapshot boot")?;
            let without = record.no_visit(r, now);
            let (subject, _) = self.start(r, &image, &eff, without, &mut timings, progress)?;
            let mut run = || {
                self.prep(r, &subject, BASE_PREP_WITHIN, &mut timings, progress)?;
                let abort = || boot::stop_checkpoint("while its plugins were looked at");
                late_plugins::running(&subject.vm.handle().vsock(), abort).inspect_err(|e| {
                    unable = takes_none(e.clone()).ok();
                })
            };
            let running = run().map_err(|e| subject.explained(e))?;
            let off = plugins.off(&running.plugins);
            if !off.is_empty() {
                let names = plugins.names(&off).join(", ");
                let without = want.without.join(", ");
                need = off;
                need.retain(|k| record.ran(&want.line_up, plugins, k) == Some(true));
                is_unknown = need.is_empty();
                return Err(PropelError::Internal(format!(
                    "{names} was off in a server without {without}"
                )));
            }
            let marks = BaseOf {
                server: want.server,
                with: plugins.all_names(),
                without: want.without.clone(),
                at_ready: want.at_ready,
                log_ready: subject.vm.handle().log_offset,
                shared: running.shared,
            };
            let (fp, marks) = (fingerprint(r, self.host), marks.mark());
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
        } else if let Some(why) = &unable {
            remember(&|record| record.takes_none(why, now))?;
        } else if is_unknown
            // It gives way to all others: what took too long did because of them, if it had the memory.
            || !(boot::stop_requested()
                || is_the_hosts(&error)
                || self.hv.out_of_memory()
                || boot::took_too_long(&error) && !boot::lacked_memory(&error))
        {
            remember(&|record| record.broken(&hash, why, false, now))?;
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

/// What a build with `--fail-on-log` looks for ([`Record::look_for`]).
fn looks_for(eff: &Effective) -> Option<Digest> {
    let patterns = eff.fail_on_log.patterns();
    (!patterns.is_empty()).then(|| crate::jcs::digest(patterns).expect("strings are JCS-safe"))
}

/// Why a server takes no plugins once it runs, if it is that what `e` says of its answer.
fn takes_none(e: PropelError) -> std::result::Result<String, PropelError> {
    match e {
        PropelError::EnvUnsupported { message, .. } => Ok(message),
        e => Err(e),
    }
}

/// The late plugins that have work running, by name, as `l` says.
fn late_at_work(l: &late_plugins::Loaded, layer: &Layer) -> Vec<String> {
    let is_late = |p: &&String| layer.late.contains(&plugin_key(p));
    l.busy.iter().filter(is_late).cloned().collect()
}

/// The plugins that want it.
fn names(shared: &Shared) -> Vec<String> {
    shared.of.keys().cloned().collect()
}

fn all_of(shared: &Shared) -> String {
    names(shared).join(" and ")
}

/// Whether a start of `server` gives the commands that more than one plugin of the base wants to the same ones as the
/// base's own start did. A late plugin that names one of them changes who of them comes first ([`Plugins::moves`]).
fn look_at_base(server: &Server, layer: &Layer) -> std::result::Result<(), Failure> {
    let Server { plugins, record, .. } = server;
    // None are if the base has them all: it is a start of these.
    if layer.late.is_empty() {
        return Ok(());
    }
    for s in &layer.base.shared {
        let late = plugins.moves(&layer.late, s);
        let (of, what) = match record.gave(plugins, s) {
            Some(to) if to != s.has => {
                let without = plugins.names(&layer.late).join(", ");
                let what = format!(
                    "{}, and one without {without} to {}",
                    given(s, to),
                    receiver(s, &s.has)
                );
                (Of::Between(Box::new((late, names(s)))), what)
            }
            // Nobody's fault: the start that follows shows it to the next build.
            None if late.is_some() && !record.has_run(plugins) => (Of::Host, only_a_start_shows(s)),
            _ => continue,
        };
        return Err(Failure::seen(Reason::NeedsStart, of, what));
    }
    Ok(())
}

/// Whether a start of `server` gives the commands that more than one plugin wants to the same ones, as far as `l`,
/// which came after a load, tells. Who comes first has a part in that, and a late plugin never does; so only the last
/// start of these plugins tells. What the load didn't touch isn't in `l`: that is the base's ([`look_at_base`]).
fn look_at_commands(
    l: &late_plugins::Loaded,
    server: &Server,
    layer: &Layer,
) -> std::result::Result<(), Failure> {
    if let Some(u) = l.unlike.first() {
        let whose = Some(u.plugin.clone()).filter(|p| !p.is_empty());
        let of = Of::Between(Box::new((whose, u.beside.clone())));
        return Err(Failure::seen(Reason::NeedsStart, of, u.what.clone()));
    }
    for s in &l.shared {
        let is_late = |name: &&String| layer.late.contains(&plugin_key(name));
        let late = s.of.keys().find(is_late).cloned();
        let (of, what) = match server.record.gave(&server.plugins, s) {
            Some(to) if to == s.has => continue,
            Some(to) => (Of::Between(Box::new((late, names(s)))), given(s, to)),
            // The next one does, and this build needs one now.
            None => (Of::Unseen(Box::new((s.clone(), late))), only_a_start_shows(s)),
        };
        return Err(Failure::seen(Reason::NeedsStart, of, what));
    }
    Ok(())
}

/// Whether `l`, which came last before the snapshot, has all that the last start of these plugins said of the late
/// ones' commands: what they registered is in it. If not, one in the base was done before they came, as one that
/// removes commands in its first tick. Or their versions don't have it any more. Nothing here tells the two apart, but
/// the start that follows does.
fn look_for_commands(
    l: &late_plugins::Loaded,
    server: &Server,
    layer: &Layer,
) -> std::result::Result<(), Failure> {
    let missed = |s: &Shared| {
        let late = s.of.keys().find(|name| layer.late.contains(&plugin_key(name)))?;
        let is_there = l.shared.iter().any(|o| o.command == s.command);
        (!is_there).then(|| (s.clone(), late.clone()))
    };
    let shared = server.record.shared(&server.plugins);
    shared.iter().find_map(missed).map_or(Ok(()), |it| {
        let what = format!("{}, and nothing shows that here", given(&it.0, &it.0.has));
        Err(Failure::seen(Reason::NeedsStart, Of::Missed(Box::new(it)), what))
    })
}

fn only_a_start_shows(shared: &Shared) -> String {
    let which = if shared.of.len() > 1 {
        "which of"
    } else {
        "whether"
    };
    format!(
        "only a start shows {which} {} gets the command /{}",
        all_of(shared),
        shared.command
    )
}

/// That a start gives `shared` to the plugin `to`, in words.
fn given(shared: &Shared, to: &str) -> String {
    format!(
        "a start gives the command /{} of {} to {}",
        shared.command,
        all_of(shared),
        receiver(shared, to)
    )
}

/// The plugin `to` that gets `shared`, in words.
fn receiver<'a>(shared: &Shared, to: &'a str) -> &'a str {
    match to {
        "" if shared.of.len() == 1 => "nobody",
        "" => "none of them",
        Shared::UNKNOWN => "one that nothing tells",
        to => to,
    }
}

/// Whether the log of the server at `vsock` says from `from` on, when the late plugins came, that one of them
/// found no network that a bake would have given it. What the base's own plugins find they have found in a
/// start without a network, as in one of a whole build.
fn look_at_log(
    r: &ResolvedRecipe,
    server: &Server,
    layer: &Layer,
    vsock: &Path,
    from: u64,
) -> std::result::Result<(), Failure> {
    if !r.only_a_bake_is_online() {
        return Ok(());
    }
    let lines = logged(vsock, from..u64::MAX).map_err(Failure::snapshot)?;
    let lines: Vec<_> = lines.into_iter().map(|l| l.text).collect();
    // Each message with the lines that belong to it, a stack trace for one.
    for entry in lines.chunk_by(|_, next| !next.starts_with('[')) {
        let Some(line) = entry.iter().find(|l| misses_network(l)) else {
            continue;
        };
        let whose = server.plugins.logged_by(entry);
        let (late, others): (BTreeSet<_>, BTreeSet<_>) = whose
            .into_iter()
            .map(str::to_owned)
            .partition(|k| layer.late.contains(k));
        if late.is_empty() && !others.is_empty() {
            continue;
        }
        let names = server.plugins.names(&late);
        let (what, of) = match &names[..] {
            [name] if others.is_empty() => (
                format!("{name} found no network, which a bake would have given it: {line}"),
                Of::Late(Fault::Unfit, Some(name.clone())),
            ),
            _ => (
                format!(
                    "somebody found no network, which a bake would have given, after {} got into a running \
                     server: {line}",
                    server.plugins.names(&layer.late).join(", ")
                ),
                Of::Late(Fault::Failed, None),
            ),
        };
        return Err(Failure::seen(Reason::NeedsBake, of, what));
    }
    Ok(())
}

/// What the server at `vsock` logged at `offsets`.
fn logged(vsock: &Path, offsets: std::ops::Range<u64>) -> Result<Vec<LogLine>> {
    let (mut ctl, _) = Control::connect(vsock, super::CONTROL_TIMEOUT)?;
    let mut lines = Vec::new();
    ctl.drain_logs(offsets.start, super::CONTROL_TIMEOUT, |mut l| {
        if l.offset < offsets.end {
            l.text = crate::console::strip_ansi(&l.text);
            lines.push(l);
        }
        Ok(())
    })?;
    Ok(lines)
}

#[cfg(test)]
mod tests;
