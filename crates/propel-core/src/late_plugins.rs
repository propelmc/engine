//! Plugins for a server that runs already: [`load`] is the one way to them, for a build that starts
//! from a server without these ([`crate::layers`]) and for `POST /v1/instances/{id}/plugins`.
//!
//! The files go to the guest over a control connection of their own
//! ([`propel_proto::plugins`] has the exchange), into the server directory's overlay, as a restored VM
//! can't get another drive. The agent in the server's JVM (`guest/load`) then does with them what
//! Paper does as it starts, and answers when a tick has passed, so a snapshot may follow at once.
//!
//! What may be loaded late is decided in two places. A caller refuses what it knows from the recipe;
//! the agent refuses what no running server can load, before anything is in place. It never leaves a
//! step out: a server that lacks something the agent needs loads nothing.
//!
//! Of a load that comes to nothing two facts matter, and [`LoadError`] has both: whether the server is
//! still what it was, and whether it is the plugins' doing. The rest follows from these: what the API
//! answers, whether the server is of any use, and what a build remembers of whom
//! ([`crate::layers::Fault`]): a refusal ([`LoadError::is_refusal`]) is in the nature of the plugins. A
//! failure needn't be, as plugins that found no network fail too.
//!
//! What a guest says is for a terminal in the end, and a plugin may have had a hand in it: it is text here,
//! without anything that a terminal would act on.
//!
//! Of one that succeeds the agent says what isn't as after a start ([`Loaded`]). Who asked for a running
//! server is told and has it; a build, whose result has to be a start's, does without it. [`running`] asks
//! which plugins a server runs, before others are loaded into copies of it.

use crate::console::strip_ansi;
use crate::digest::Sha256Hex;
use crate::error::duration_ms;
use crate::vsock::{self, CONNECT_RETRY, Control};
use crate::{PropelError, Result};
use propel_proto::api::{LoadPluginsRequest, MAX_LOAD_PLUGINS_TIMEOUT_MS};
use propel_proto::control::{ControlError, ControlErrorCode, Event, GuestFrame, Op, Reply};
use propel_proto::plugins::{self, LOG_BYTES, LOG_LINES, LoadPluginsResult, NotLoaded, Shared, Unlike};
use propel_proto::vsock::CONTROL_PORT;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use propel_proto::plugins::{LoadedPlugin, MAX_BYTES};

/// How long a guest may take to get the files. It has them in a moment, or never.
const TAKE_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });
/// How long the server may take to say what runs.
const ASK_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });
/// How long the reply may take past the guest's own deadline.
const REPLY_MARGIN: Duration = Duration::from_secs(10);
const CHUNK: usize = 256 << 10;
/// The most a guest may log with its answer: three bytes for each that isn't UTF-8.
const MAX_LOG: usize = 3 * LOG_BYTES as usize;

/// A file of the host's for the server's `plugins/`.
#[derive(Debug)]
pub struct PluginFile {
    /// As in a recipe: `plugins/Foo.jar` is a plugin to load, any deeper path a file for one, which is
    /// there before the first plugin loads. Not `plugins/update/`.
    pub dest: String,
    pub sha256: Sha256Hex,
    /// Its content ([`crate::store::Store::blob`]), opened as its turn comes: a request has more files
    /// than a daemon may keep open. One that is gone by then ends the load before it changed anything.
    pub path: PathBuf,
    pub bytes: u64,
}

/// Whose server gets plugins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    /// Somebody's who uses it.
    InUse,
    /// A build's, that becomes a snapshot: its guest looks after it as after one that starts.
    InABuild,
}

/// The plugins run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// In the order they were enabled in.
    pub plugins: Vec<LoadedPlugin>,
    /// What may be otherwise than after a start with them ([`plugins::Loaded::problems`]).
    pub problems: Vec<String>,
    /// The commands that more than one plugin wants ([`plugins::Loaded::shared`]).
    pub shared: Vec<Shared>,
    /// What makes it another server than a start's.
    pub unlike: Vec<Unlike>,
    /// The plugins from before that don't run, as they didn't before.
    pub off: Vec<String>,
    /// Those that have work running aside ([`plugins::Loaded::busy`]).
    pub busy: Vec<String>,
    /// How long the server took, without the files' way into the guest.
    pub load_ms: u64,
    /// Where the server's log stood before: what the plugins said follows.
    pub log_offset: u64,
}

/// Why the plugins don't run.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadError {
    /// What the API answers: `plugin_load_failed`, with the end of the server's log, if it was
    /// changed; `invalid_argument` if it wasn't and that is the plugins' doing; `env_unsupported` if the server
    /// takes none, or has no room for these. Else what went wrong.
    pub error: PropelError,
    /// Whether the server may have a part of the plugins. It is of no use any more then: end it, and
    /// make no snapshot of it.
    pub changed: bool,
    /// Whether it is the plugins' doing, as far as that can be told. Never so for one that took too
    /// long, or was heard of no more.
    pub theirs: bool,
    /// Whether the guest was heard of no more, which says nothing of the plugins: its host may have ended it.
    pub is_lost: bool,
    /// The plugin that it is about, if it is about one.
    pub plugin: Option<String>,
}

impl LoadError {
    /// Whether such a server doesn't take these files, whatever happens to be the case around it.
    pub fn is_refusal(&self) -> bool {
        self.theirs && !self.changed
    }

    fn refused(why: String, plugin: Option<String>) -> LoadError {
        LoadError {
            error: PropelError::InvalidArgument(why),
            changed: false,
            theirs: true,
            is_lost: false,
            plugin,
        }
    }

    fn failed(message: String, log_tail: Vec<String>) -> LoadError {
        LoadError {
            error: PropelError::PluginLoadFailed { message, log_tail },
            changed: true,
            theirs: false,
            is_lost: false,
            plugin: None,
        }
    }
}

/// Nothing was changed, and it isn't the plugins' doing.
impl From<PropelError> for LoadError {
    fn from(error: PropelError) -> LoadError {
        LoadError {
            error,
            changed: false,
            theirs: false,
            is_lost: false,
            plugin: None,
        }
    }
}

/// The refusal of a volume-backed instance: its server directory is on the volume, and what a failed
/// load left there would be in every later server on it.
pub fn volume_refused(instance: &str, volume: &str) -> PropelError {
    PropelError::DurableIneligible {
        id: instance.to_owned(),
        reason: format!(
            "it writes volume {volume}, which would keep plugins that fail; a volume gets its plugins \
             from the snapshot it is made of"
        ),
    }
}

/// Where each file of `req` goes and what it holds, by the names a build gives them: checked, but for
/// their sizes, which [`load`] does.
pub fn requested(req: &LoadPluginsRequest) -> Result<Vec<(String, Sha256Hex)>> {
    if !(1..=MAX_LOAD_PLUGINS_TIMEOUT_MS).contains(&req.timeout_ms) {
        return Err(PropelError::InvalidArgument(format!(
            "timeout_ms: {} isn't between 1 and {MAX_LOAD_PLUGINS_TIMEOUT_MS}",
            req.timeout_ms
        )));
    }
    let sha = |s: &str| Sha256Hex::from_api(s).map_err(PropelError::InvalidArgument);
    let jars = req.plugins.iter().map(|p| {
        let dest = format!("{}{}", plugins::DIR, p.file_name);
        if !plugins::is_jar(&dest) {
            return Err(PropelError::InvalidArgument(format!(
                "{:?} isn't a jar's plain file name",
                p.file_name
            )));
        }
        Ok((dest, sha(&p.sha256)?))
    });
    let files = req.files.iter().map(|f| Ok((f.dest.clone(), sha(&f.sha256)?)));
    let wanted = jars.chain(files).collect::<Result<Vec<_>>>()?;
    let dests: Vec<&str> = wanted.iter().map(|(dest, _)| dest.as_str()).collect();
    match plugins::dests_problem(&dests) {
        Some(p) => Err(PropelError::InvalidArgument(p)),
        None => Ok(wanted),
    }
}

/// Loads `files` into the server of the running VM whose vsock socket is `uds`, and returns once they
/// have been enabled for a tick. `timeout` is the server's, once it has the files. `abort` is asked every
/// 100 ms: its error, which it then goes on to return, ends the wait but not what the server is doing.
/// End the VM then.
///
/// One call at a time per server.
pub fn load(
    uds: &Path,
    server: Server,
    files: &[PluginFile],
    timeout: Duration,
    abort: impl Fn() -> Result<()>,
) -> std::result::Result<Loaded, LoadError> {
    let op = Op::LoadPlugins {
        files: list(files)?,
        timeout_ms: duration_ms(timeout),
        in_a_build: server == Server::InABuild,
    };
    ask(uds, files, op, timeout, &abort)
}

/// The plugins that the server of the VM whose vsock socket is `uds` runs, and the commands that they share.
/// `abort` as for [`load`].
pub fn running(uds: &Path, abort: impl Fn() -> Result<()>) -> Result<Loaded> {
    let op = Op::LoadPlugins {
        files: Vec::new(),
        timeout_ms: duration_ms(ASK_TIMEOUT),
        in_a_build: false,
    };
    ask(uds, &[], op, ASK_TIMEOUT, &abort).map_err(|e| e.error)
}

fn ask(
    uds: &Path,
    files: &[PluginFile],
    op: Op,
    timeout: Duration,
    abort: &dyn Fn() -> Result<()>,
) -> std::result::Result<Loaded, LoadError> {
    let (mut ctl, id, log_offset) = hand_over(uds, files, op, abort)?;

    // The server may have a part of them from here on, unless the guest says that it doesn't.
    let deadline = Instant::now() + timeout + REPLY_MARGIN;
    let (mut log, mut log_bytes) = (Vec::new(), 0);
    loop {
        let frame = match ctl.next_for(id, deadline, abort) {
            Ok(Some(f)) => f,
            Ok(None) => {
                return Err(LoadError::failed(
                    format!("the server wasn't done with them after {timeout:?}"),
                    log,
                ));
            }
            Err(e) => {
                return Err(match abort() {
                    Err(error) => LoadError {
                        error,
                        ..LoadError::failed(String::new(), Vec::new())
                    },
                    Ok(()) => LoadError {
                        is_lost: true,
                        ..LoadError::failed(format!("the server was heard of no more: {e}"), log)
                    },
                });
            }
        };
        let reply = match frame {
            GuestFrame::Event {
                event: Event::Log { text, .. },
                ..
            } => {
                log_bytes += text.len();
                if log.len() == LOG_LINES || log_bytes > MAX_LOG {
                    return Err(LoadError::failed("the guest's log had no end".into(), log));
                }
                log.push(strip_ansi(&text));
                continue;
            }
            // Its word that nothing was changed.
            GuestFrame::Reply(Reply::Err { error, .. }) => return Err(guest_error(error)),
            GuestFrame::Reply(r) => r.into_result(),
            f => return Err(LoadError::failed(unexpected(&f), log)),
        };
        return match reply {
            Ok(LoadPluginsResult::Loaded(l)) => Ok(Loaded {
                plugins: l.plugins.iter().map(plain_plugin).collect(),
                problems: l.problems.iter().map(|p| plain(p)).collect(),
                shared: l.shared.iter().map(plain_shared).collect(),
                unlike: l.unlike.iter().map(plain_unlike).collect(),
                off: l.off.iter().map(|p| plain(p)).collect(),
                busy: l.busy.iter().map(|p| plain(p)).collect(),
                load_ms: l.load_ms,
                log_offset,
            }),
            Ok(LoadPluginsResult::NotLoaded(n)) => Err(not_loaded(n, log)),
            Err(e) => Err(LoadError::failed(plain(&e.message), log)),
        };
    }
}

/// Gives the guest the files that `op` tells of: the connection the reply will come on, the request's id, and where
/// the server's log stands. Whatever goes wrong here changes nothing in the server.
fn hand_over(
    uds: &Path,
    files: &[PluginFile],
    op: Op,
    abort: &dyn Fn() -> Result<()>,
) -> std::result::Result<(Control, u64, u64), LoadError> {
    let deadline = Instant::now() + TAKE_TIMEOUT;
    let left = || deadline.saturating_duration_since(Instant::now());
    let late = || PropelError::timeout("the guest to take the plugins", TAKE_TIMEOUT);

    let mut ctl = Control::on(vsock::connect_with(
        uds,
        CONTROL_PORT,
        left(),
        CONNECT_RETRY,
        abort,
    )?)?;
    ctl.hello(left())?;
    let id = ctl.request(op, left())?;
    let log_offset = match ctl.next_for(id, deadline, abort)?.ok_or_else(late)? {
        GuestFrame::Event {
            event: Event::Send { log_offset },
            ..
        } => log_offset,
        GuestFrame::Reply(Reply::Err { error, .. }) => return Err(guest_error(error)),
        f => return Err(PropelError::Internal(unexpected(&f)).into()),
    };
    let mut buf = vec![0; CHUNK];
    for f in files {
        let read = |e| PropelError::io("read", Path::new(&f.dest), e);
        let mut from = File::open(&f.path).map_err(read)?;
        let mut left = f.bytes;
        while left > 0 {
            let want = usize::try_from(left).unwrap_or(CHUNK).min(CHUNK);
            from.read_exact(&mut buf[..want]).map_err(read)?;
            if !ctl.send_raw(&buf[..want], deadline, abort)? {
                return Err(late().into());
            }
            left -= want as u64;
        }
    }
    Ok((ctl, id, log_offset))
}

fn unexpected(f: &GuestFrame) -> String {
    format!("the guest answered `load_plugins` with {f:?}")
}

/// An error reply: nothing was changed, and it isn't the plugins' doing, unless they are too big.
fn guest_error(e: ControlError) -> LoadError {
    let message = plain(&e.message);
    let theirs = e.code == ControlErrorCode::NoRoom;
    let error = match e.code {
        ControlErrorCode::Unsupported | ControlErrorCode::NoRoom => PropelError::EnvUnsupported {
            message,
            remedy: None,
        },
        _ => vsock::control_error(ControlError { message, ..e }),
    };
    LoadError {
        theirs,
        ..error.into()
    }
}

/// `text` without what a terminal would act on.
fn plain(text: &str) -> String {
    let is_shown = |c: &char| !c.is_control();
    strip_ansi(text).chars().filter(is_shown).collect()
}

fn plain_plugin(p: &LoadedPlugin) -> LoadedPlugin {
    LoadedPlugin {
        name: plain(&p.name),
        version: plain(&p.version),
    }
}

fn plain_shared(s: &Shared) -> Shared {
    Shared {
        command: plain(&s.command),
        has: plain(&s.has),
        of: s.of.iter().map(|(p, how)| (plain(p), plain(how))).collect(),
    }
}

fn plain_unlike(u: &Unlike) -> Unlike {
    Unlike {
        plugin: plain(&u.plugin),
        what: plain(&u.what),
        beside: u.beside.iter().map(|p| plain(p)).collect(),
    }
}

fn not_loaded(n: NotLoaded, log: Vec<String>) -> LoadError {
    let n = NotLoaded {
        why: plain(&n.why),
        plugin: n.plugin.as_deref().map(plain),
        ..n
    };
    match (n.changed, n.theirs) {
        (true, theirs) => LoadError {
            theirs,
            plugin: n.plugin,
            ..LoadError::failed(n.why, log)
        },
        (false, true) => LoadError::refused(n.why, n.plugin),
        (false, false) => PropelError::Internal(n.why).into(),
    }
}

/// What the guest is told of `files`.
fn list(files: &[PluginFile]) -> std::result::Result<Vec<plugins::PluginFile>, LoadError> {
    let list: Vec<_> = files
        .iter()
        .map(|f| plugins::PluginFile {
            dest: f.dest.clone(),
            bytes: f.bytes,
            sha256: f.sha256.to_string(),
        })
        .collect();
    match plugins::request_problem(&list) {
        Some(p) => Err(LoadError::refused(p, None)),
        None => Ok(list),
    }
}

#[cfg(all(test, unix))]
mod tests;
