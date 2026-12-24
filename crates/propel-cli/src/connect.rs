//! `propel-engine connect [--no-start]` (docs/api-v1.md, "Machine CLI"): where a client reaches
//! this host's daemon, for software that talks to the HTTP API itself. One short-lived run that
//! prints a [`Connection`] and exits: no proxy, nothing left running but the daemon.
//!
//! - **Windows** ([`WslBridge`]): [`WslBridge::ensure`] — the distro started if it sleeps (its
//!   progress lines on stderr), an idle daemon of another build upgraded — then the daemon's API
//!   token mirrored to its owner-only file again (a client that got `401` runs `connect` once
//!   more). The endpoint is the token-authenticated TCP API. `--no-start` is
//!   [`WslBridge::probe`], which changes nothing: no lock, no start, no upgrade, no token
//!   mirrored. A sleeping distro is `running: false` and left asleep, and a daemon of another
//!   build is reported as it is.
//! - **macOS** ([`crate::mac`]): the daemon's Unix socket, once an idle daemon of another build is
//!   replaced and one started if none runs. `--no-start` does neither.
//! - **Linux** (the daemon's Unix socket, or `--host` / `PROPEL_HOST`): `GET /v1/health`, which
//!   socket activation (or, for root without systemd, a session daemon) answers. `--no-start`
//!   never wakes a daemon ([`awake_local`]): when the target is the socket `propel.socket`
//!   listens on (the default one, or `/run/propel/propel.sock` named by `--host`) and
//!   `propel.service` is installed, systemd's `ActiveState` is asked first, and `inactive`,
//!   `failed` or `deactivating` is `running: false` without connecting; a socket nothing
//!   listens on is `running: false` too.
//!
//! A daemon of another API version is `version_mismatch` on every platform, `--no-start` too
//! ([`same_api`]).
//!
//! The token itself is never printed: `token_file` names the file it is in (`null` for a Unix
//! socket, which needs none, when `PROPEL_API_TOKEN` supplies it, and for an `http://` host
//! with no readable token file).

use crate::cli::{ConnectArgs, Host};
use crate::client::{Client, Target};
use crate::ctx::{Ctx, Platform};
use crate::handshake::Policy;
use crate::wsl::WslBridge;
use crate::{Out, emit_json, line};
use propel_core::setup::{DAEMON_SOCKET, SERVICE_PATH, SERVICE_UNIT, SOCKET_PATH};
use propel_core::{PropelError, Result};
use propel_proto::api::{BackendId, Health};
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a health request may take: a socket-activated daemon answers within seconds; a
/// wedged one fails the command instead of hanging it.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// What `propel-engine connect --json` prints (API v1: fields are only ever added).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Connection {
    /// The API version this binary speaks (`Propel-Api`).
    pub api: u32,
    /// The daemon answered (`false` only with `--no-start`).
    pub running: bool,
    /// `unix:PATH` or `http://HOST:PORT`.
    pub endpoint: String,
    /// The file holding the bearer token for an `http://` endpoint; never the token.
    pub token_file: Option<PathBuf>,
    /// The daemon's build when it runs, else this binary's (what a start runs).
    pub engine: Engine,
    /// What runs instances (`null` when not running).
    pub backend: Option<BackendId>,
    /// `Health.features` (empty when not running).
    pub features: Vec<String>,
    /// A daemon that isn't running starts on the next request (socket activation, a session
    /// daemon, a sleeping distro): what the human output says.
    #[serde(skip)]
    pub on_demand: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Engine {
    pub version: String,
    pub build_id: String,
}

impl Connection {
    /// The connection at `endpoint` once `health` (if any) answered; `build_id` is this
    /// binary's, for a daemon that isn't running.
    fn new(
        endpoint: String,
        token_file: Option<PathBuf>,
        build_id: &str,
        health: Option<Health>,
        on_demand: bool,
    ) -> Connection {
        let engine = match &health {
            Some(h) => Engine {
                version: h.version.clone(),
                build_id: h.build_id.clone(),
            },
            None => Engine {
                version: env!("CARGO_PKG_VERSION").to_owned(),
                build_id: build_id.to_owned(),
            },
        };
        Connection {
            api: propel_proto::API_VERSION,
            running: health.is_some(),
            endpoint,
            token_file,
            engine,
            backend: health.as_ref().map(|h| h.backend),
            features: health.map(|h| h.features).unwrap_or_default(),
            on_demand,
        }
    }
}

pub fn run(
    ctx: &Ctx,
    a: &ConnectArgs,
    host: Option<&Host>,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let c = connect(ctx, host, a.no_start, o, err)?;
    show(&c, o, out)
}

/// The [`Connection`] for this host (or `--host`), starting the daemon unless `no_start`.
pub fn connect(
    ctx: &Ctx,
    host: Option<&Host>,
    no_start: bool,
    o: Out,
    err: &mut dyn Write,
) -> Result<Connection> {
    if host.is_none() {
        match &ctx.platform {
            Platform::Wsl(b) => return bridged(b, no_start, o, err),
            Platform::Mac if no_start => {
                crate::mac::for_us(ctx)?;
                crate::mac::set_up(&ctx.store())?;
            }
            Platform::Mac => drop(crate::client::connect(ctx, None, Policy::Strict, o, err)?),
            Platform::Linux => {}
        }
    }
    direct(ctx, host, no_start)
}

fn bridged(b: &WslBridge, no_start: bool, o: Out, err: &mut dyn Write) -> Result<Connection> {
    let there = |h| Connection::new(b.url(), Some(b.token_path()), &b.build_id, h, true);
    if no_start {
        return Ok(there(b.probe()?));
    }
    let mut sp = crate::ui::Spinner::new(o.ui, o.quiet, err);
    let h = b.ensure(Policy::Strict, &mut |m| sp.step(m))?;
    sp.finish_phase(None);
    drop(sp);
    // Every time: a distro that was set up again has a new token.
    b.mirror_token()?;
    Ok(there(Some(h)))
}

fn direct(ctx: &Ctx, host: Option<&Host>, no_start: bool) -> Result<Connection> {
    let client = Client::new(ctx, host);
    let (endpoint, token_file) = match &client.target {
        Target::Unix(p) => (format!("unix:{}", p.display()), None),
        Target::Tcp { addr, .. } => (format!("http://{addr}"), crate::client::token_file(ctx)),
    };
    let h = if no_start {
        awake_local(ctx, host)?.map(|(h, _)| h)
    } else {
        Some(health(&client, PROBE_TIMEOUT)?)
    };
    let default = default_target(ctx, host);
    let on_demand = systemd_socket(&client, default)
        && (ctx.system.path(SOCKET_PATH).exists() || (default && ctx.autostart));
    Ok(Connection::new(
        endpoint,
        token_file,
        env!("PROPEL_BUILD_ID_RESOLVED"),
        h,
        on_demand,
    ))
}

/// No `--host`, and the default is this host's socket ([`Ctx::local_http`] unset).
fn default_target(ctx: &Ctx, host: Option<&Host>) -> bool {
    host.is_none() && ctx.local_http.is_none()
}

/// Whether `c` reaches the socket `propel.socket` listens on: this host's default socket, or
/// [`DAEMON_SOCKET`] named by `--host` / `PROPEL_HOST`.
fn systemd_socket(c: &Client, default: bool) -> bool {
    default || matches!(&c.target, Target::Unix(p) if p == Path::new(DAEMON_SOCKET))
}

/// Whether systemd reports `propel.service` stopped or stopping (`ActiveState` `inactive`,
/// `failed` or `deactivating`), so that connecting would start it (again). Anything else is no
/// such answer — `active`, `activating` (it is starting anyway), a `systemctl` that can't be
/// asked — and the socket is asked then.
fn service_stopped(ctx: &Ctx) -> bool {
    ctx.runner
        .output(&["systemctl", "show", "-p", "ActiveState", "--value", SERVICE_UNIT])
        .is_ok_and(|s| matches!(s.trim(), "inactive" | "failed" | "deactivating"))
}

/// The daemon at `host` (else this host's socket or [`Ctx::local_http`]) if it runs, with a
/// client for it — never woken: on `propel.socket`'s socket with `propel.service` installed, a
/// service systemd reports stopped is not running (connecting would socket-activate it), and
/// neither is a socket nothing listens on. With nothing set up to answer (no unit, no socket,
/// no session daemon to start) it is the client's own `daemon_unreachable`, which says so.
pub fn awake_local(ctx: &Ctx, host: Option<&Host>) -> Result<Option<(Health, Client)>> {
    awake_within(ctx, host, PROBE_TIMEOUT)
}

/// [`awake_local`], for a caller that won't wait [`PROBE_TIMEOUT`] for a daemon that hangs.
pub fn awake_within(ctx: &Ctx, host: Option<&Host>, limit: Duration) -> Result<Option<(Health, Client)>> {
    let c = Client::new(ctx, host).without_autostart();
    let default = default_target(ctx, host);
    if systemd_socket(&c, default) && ctx.system.path(SERVICE_PATH).exists() && service_stopped(ctx) {
        return Ok(None);
    }
    let set_up = !default || ctx.autostart || ctx.system.path(SOCKET_PATH).exists();
    if set_up && !c.listening()? {
        return Ok(None);
    }
    Ok(Some((health(&c, limit)?, c)))
}

/// `GET /v1/health` ([`same_api`]).
fn health(c: &Client, limit: Duration) -> Result<Health> {
    same_api(c.clone().with_timeout(limit).get("/v1/health")?)
}

/// `h`, refused as `version_mismatch` from a daemon of another API version: what `connect`
/// reports is only ever a daemon this binary's clients can talk to.
pub fn same_api(h: Health) -> Result<Health> {
    if h.api != propel_proto::API_VERSION {
        return Err(PropelError::VersionMismatch {
            client: env!("PROPEL_BUILD_ID_RESOLVED").to_owned(),
            daemon: h.build_id,
            remedy: Some(format!(
                "the daemon speaks API v{}, this propel-engine v{}: install matching versions",
                h.api,
                propel_proto::API_VERSION
            )),
        });
    }
    Ok(h)
}

fn show(c: &Connection, o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, c);
    }
    if o.quiet {
        return Ok(());
    }
    let state = match &c.backend {
        Some(b) => format!(
            "running propel-engine {} (build {}) on {b}",
            c.engine.version, c.engine.build_id
        ),
        None if c.on_demand => "not running (the next request starts it)".to_owned(),
        None => "not running".to_owned(),
    };
    line(out, format!("daemon    {state}"))?;
    line(out, format!("endpoint  {}", c.endpoint))?;
    if let Some(t) = &c.token_file {
        line(out, format!("token     {}", t.display()))?;
    }
    if !c.features.is_empty() {
        line(out, format!("features  {}", c.features.join(" ")))?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
