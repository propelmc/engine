//! `propel-engine ping <TARGET>`: a real Server List Ping (handshake → status → ping/pong) to an
//! address, or to an instance's forwarded game port.

use crate::Out;
use crate::cli::PingArgs;
use crate::ui::Style;
use propel_core::mc::slp::{self, SlpError, SlpResult};
use propel_core::{PropelError, Result};
use std::io::Write;
use std::net::SocketAddr;
use std::time::Duration;

/// An address target's socket addresses; `None` for an instance name.
pub fn address(target: &str) -> Option<Result<Vec<SocketAddr>>> {
    slp::is_address(target).then(|| slp::resolve(target).map_err(PropelError::InvalidArgument))
}

/// A failed ping as a [`PropelError`]: a timeout, nothing Minecraft-speaking there
/// (`not_found`: refused, reset, or another protocol), or a local I/O failure.
pub fn slp_error(target: &str, timeout: Duration, e: SlpError) -> PropelError {
    match e {
        SlpError::Io(e) if propel_core::error::is_timeout(&e) => {
            PropelError::timeout(format!("Server List Ping to {target}"), timeout)
        }
        SlpError::Io(e) => PropelError::NotFound {
            kind: "server".into(),
            id: format!("{target} ({e})"),
        },
        SlpError::Protocol(m) => PropelError::NotFound {
            kind: "Minecraft server".into(),
            id: format!("{target} (not answering as a Minecraft server: {m})"),
        },
    }
}

pub fn render(r: &SlpResult, s: Style) -> String {
    let players = r
        .players
        .as_ref()
        .map_or_else(|| "?/?".to_owned(), |p| format!("{}/{}", p.online, p.max));
    format!(
        "{} {}  {} {}  {players} players  {}  {}",
        s.ok("✓"),
        s.accent(&r.address),
        s.strong(&r.version),
        s.dim(format!("(protocol {})", r.protocol)),
        s.dim(format!("{:?}", r.motd)),
        s.ok(format!("{:.1} ms", r.latency_ms))
    )
}

pub fn ping(c: &crate::client::Client, a: &PingArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let target = crate::instances::pick(c, a.target.as_deref(), "propel-engine ping <name>")?;
    let addrs = match address(&target) {
        Some(addrs) => addrs?,
        None => crate::instances::ping_target(c, &target)?,
    };
    let timeout = Duration::from_millis(a.timeout.as_millis().max(1));
    let r = slp::ping_any(&addrs, timeout).map_err(|e| slp_error(&target, timeout, e))?;
    if o.json {
        return crate::emit_json(out, &r);
    }
    writeln!(out, "{}", render(&r, o.style())).map_err(PropelError::internal)
}

/// `ping <INSTANCE>` or `ping` with the WSL2 distro asleep, answered without waking it: no
/// instance runs there.
pub fn ping_asleep(a: &PingArgs) -> Result<()> {
    match a.target.as_deref() {
        None => crate::instances::sole(&[], "propel-engine ping <name>").map(drop),
        Some(t) => Err(crate::instances::asleep_not_found("running instance", t)),
    }
}
