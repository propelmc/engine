//! Plugins for a server that runs already: [`load`] is the one way to them, for a build that starts
//! from a server without plugins and for `POST /v1/instances/{id}/plugins`.
//!
//! The files go to the guest over a control connection of their own
//! ([`propel_proto::plugins`] has the exchange), into the server directory's overlay, as a restored VM
//! can't get another drive. The agent in the server's JVM (`guest/load`) then does with them what
//! Paper does as it starts, and answers when a tick has passed, so a snapshot may follow at once.
//!
//! What may be loaded late is decided in two places. A caller refuses what it knows from the recipe;
//! the agent refuses what no running server can load, before anything is in place
//! ([`LoadError::Refused`]). It never leaves a step out: a server that lacks something the agent
//! needs fails the load.

use crate::console::strip_ansi;
use crate::digest::Sha256Hex;
use crate::error::duration_ms;
use crate::vsock::{self, CONNECT_RETRY, Control};
use crate::{PropelError, Result};
use propel_proto::api::LoadPluginsRequest;
use propel_proto::control::{ControlError, ControlErrorCode, Event, GuestFrame, Op, Reply};
use propel_proto::plugins::{self, LoadPluginsResult};
use propel_proto::vsock::CONTROL_PORT;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use propel_proto::plugins::{LoadedPlugin, MAX_BYTES};

/// How long the reply may take past the guest's own deadline.
const REPLY_MARGIN: Duration = Duration::from_secs(5);
/// The most log lines an error carries.
const LOG_TAIL: usize = 100;
const CHUNK: usize = 256 << 10;

/// A file of the host's for the server's `plugins/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginFile {
    /// As in a recipe: `plugins/Foo.jar` is a plugin to load, any deeper path a file for one, which is
    /// there before the first plugin loads. Not `plugins/update/`.
    pub dest: String,
    pub sha256: Sha256Hex,
    /// Where its content is, a blob of the store's.
    pub path: PathBuf,
}

/// The plugins run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// In the order they were enabled in.
    pub plugins: Vec<LoadedPlugin>,
    /// How long the server took, without the files' way into the guest.
    pub load_ms: u64,
    /// Where the server's log stood before: what the plugins said follows.
    pub log_offset: u64,
}

/// Why the plugins don't run.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadError {
    /// Refused before anything was in place: the server is as it was. The same files are refused
    /// again.
    Refused(String),
    /// The plugins' doing: one didn't load or enable, or the server crashed or hung over them. It is of
    /// no use any more, and the same files would do it again. `log_tail` is what the server logged.
    Failed { message: String, log_tail: Vec<String> },
    /// Not the plugins' doing: `abort`'s error, a guest that is gone, one from before there was an
    /// agent. With `loading` the server had the files by then, and may have a part of the plugins.
    Other { error: PropelError, loading: bool },
}

impl LoadError {
    /// Whether the same files would fail the same way.
    pub fn is_the_plugins(&self) -> bool {
        !matches!(self, LoadError::Other { .. })
    }

    /// Whether the server may not be what it was before.
    pub fn changed_the_server(&self) -> bool {
        match self {
            LoadError::Refused(_) => false,
            LoadError::Failed { .. } => true,
            LoadError::Other { loading, .. } => *loading,
        }
    }
}

impl From<LoadError> for PropelError {
    fn from(e: LoadError) -> PropelError {
        match e {
            LoadError::Refused(why) => PropelError::InvalidArgument(why),
            LoadError::Failed { message, log_tail } => PropelError::PluginLoadFailed { message, log_tail },
            LoadError::Other { error, .. } => error,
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

/// Where each file of `req` goes and what it holds, by the names a build gives them. What is wrong with
/// the destinations, [`load`] says.
pub fn requested(req: &LoadPluginsRequest) -> Result<Vec<(String, Sha256Hex)>> {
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
    jars.chain(files).collect()
}

/// Loads `files` into the server of the running VM whose vsock socket is `uds`, and returns once they
/// have been enabled for a tick. `timeout` bounds all of it. `abort` is asked every 100 ms; its
/// error ends the wait, not what the server is doing: end the VM then.
///
/// One call at a time per server.
pub fn load(
    uds: &Path,
    files: &[PluginFile],
    timeout: Duration,
    abort: impl Fn() -> Result<()>,
) -> std::result::Result<Loaded, LoadError> {
    let abort: &dyn Fn() -> Result<()> = &abort;
    let before = |error| LoadError::Other {
        error,
        loading: false,
    };
    let list = list(files)?;
    let deadline = Instant::now() + timeout;
    let left = || deadline.saturating_duration_since(Instant::now());
    let late = || before(PropelError::timeout("the guest to take the plugins", timeout));

    let stream = vsock::connect_with(uds, CONTROL_PORT, left(), CONNECT_RETRY, abort).map_err(before)?;
    let mut ctl = Control::on(stream).map_err(before)?;
    ctl.hello(left()).map_err(before)?;
    let op = Op::LoadPlugins {
        files: list.clone(),
        timeout_ms: duration_ms(left()),
    };
    let id = ctl.request(op, left()).map_err(before)?;
    let log_offset = match ctl.next_for(id, deadline, abort).map_err(before)? {
        None => return Err(late()),
        Some(GuestFrame::Event {
            event: Event::Send { log_offset },
            ..
        }) => log_offset,
        Some(GuestFrame::Reply(Reply::Err { error, .. })) => return Err(refusal(error)),
        Some(f) => return Err(before(unexpected(&f))),
    };
    for (file, listed) in files.iter().zip(&list) {
        if !send(&mut ctl, &file.path, listed.bytes, deadline, abort).map_err(before)? {
            return Err(late());
        }
    }

    let failed = |message: String| LoadError::Failed {
        message,
        log_tail: log_since(uds, log_offset),
    };
    let during = |error| LoadError::Other { error, loading: true };
    match ctl.next_for(id, deadline + REPLY_MARGIN, abort).map_err(during)? {
        None => Err(failed(hung(timeout))),
        Some(GuestFrame::Reply(Reply::Err { error, .. })) => Err(match error.code {
            ControlErrorCode::PluginsRefused => LoadError::Refused(error.message),
            ControlErrorCode::PluginsFailed => failed(error.message),
            ControlErrorCode::Timeout => failed(hung(timeout)),
            ControlErrorCode::JavaNotRunning => failed("the server crashed as it loaded them".into()),
            _ => during(vsock::control_error(error)),
        }),
        Some(GuestFrame::Reply(r)) => {
            let r: LoadPluginsResult = r.into_result().map_err(|e| during(vsock::control_error(e)))?;
            Ok(Loaded {
                plugins: r.loaded,
                load_ms: r.load_ms,
                log_offset,
            })
        }
        Some(f) => Err(during(unexpected(&f))),
    }
}

fn hung(timeout: Duration) -> String {
    format!(
        "the server wasn't done with them after {}",
        crate::error::human_ms(duration_ms(timeout))
    )
}

fn unexpected(f: &GuestFrame) -> PropelError {
    PropelError::Internal(format!("the guest answered `load_plugins` with {f:?}"))
}

/// The guest's answer to the request alone: nothing was sent yet.
fn refusal(e: ControlError) -> LoadError {
    let old = e.code == ControlErrorCode::Unsupported && e.message.starts_with("unknown op");
    match e.code {
        ControlErrorCode::PluginsRefused => LoadError::Refused(e.message),
        _ => LoadError::Other {
            error: if old {
                PropelError::EnvUnsupported {
                    message: "this server is from a Propel that couldn't load plugins into a running one"
                        .into(),
                    remedy: Some("build its snapshot again".into()),
                }
            } else if e.code == ControlErrorCode::Unsupported {
                PropelError::EnvUnsupported {
                    message: e.message,
                    remedy: None,
                }
            } else {
                vsock::control_error(e)
            },
            loading: false,
        },
    }
}

/// What the guest is told of `files`.
fn list(files: &[PluginFile]) -> std::result::Result<Vec<plugins::PluginFile>, LoadError> {
    let mut list = Vec::with_capacity(files.len());
    for f in files {
        let meta = std::fs::metadata(&f.path).map_err(|e| LoadError::Other {
            error: PropelError::io("read", &f.path, e),
            loading: false,
        })?;
        list.push(plugins::PluginFile {
            dest: f.dest.clone(),
            bytes: meta.len(),
            sha256: f.sha256.to_string(),
        });
    }
    match plugins::request_problem(&list) {
        Some(p) => Err(LoadError::Refused(p)),
        None => Ok(list),
    }
}

/// Sends the `bytes` bytes of the file at `path`; `false` at the deadline.
fn send(
    ctl: &mut Control,
    path: &Path,
    bytes: u64,
    deadline: Instant,
    abort: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    let read = |e| PropelError::io("read", path, e);
    let mut f = std::fs::File::open(path).map_err(read)?;
    let mut left = bytes;
    let mut buf = vec![0; CHUNK];
    while left > 0 {
        let want = usize::try_from(left).unwrap_or(CHUNK).min(CHUNK);
        f.read_exact(&mut buf[..want]).map_err(read)?;
        if !ctl.send_raw(&buf[..want], deadline, abort)? {
            return Ok(false);
        }
        left -= want as u64;
    }
    Ok(true)
}

/// The last lines the server logged since `from`; none from a guest that no longer answers.
fn log_since(uds: &Path, from: u64) -> Vec<String> {
    const TIMEOUT: Duration = Duration::from_secs(2);
    let mut tail = std::collections::VecDeque::new();
    if let Ok((mut ctl, _)) = Control::connect(uds, TIMEOUT) {
        let _ = ctl.drain_logs(from, TIMEOUT, |l| {
            tail.push_back(strip_ansi(&l.text));
            if tail.len() > LOG_TAIL {
                tail.pop_front();
            }
            Ok(())
        });
    }
    tail.into()
}

#[cfg(all(test, unix))]
mod tests;
