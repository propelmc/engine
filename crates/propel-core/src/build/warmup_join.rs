//! `snapshot.warmup_join`: before the snapshot a throwaway player ([`WARMUP_PLAYER`]) visits the server, so
//! that no restored one meets its first.
//!
//! It comes twice ([`before_snapshot`]):
//!
//! 1. The first visit has the server load and compile the code of a join. It leaves behind chunks, often
//!    just generated, which Paper unloads and saves 10 s later. Each restored server would do that again,
//!    in CPU time, and in memory of its own for each page it writes, so the server does it now ([`unload`]).
//! 2. Then no chunk is loaded, though, and a player who logs in waits for those around its spawn, whose
//!    loading Paper looks at once a tick. So the player comes again and leaves them loaded. It comes to
//!    where it stood, and leaves with fewer chunks than the first time: what the second visit had to
//!    generate, each restored server would save after all (`save-all flush` leaves out chunks that aren't
//!    done, and those around new ones never are).
//!
//! Only the first visit is a must. What the rest would have done, each server without it does itself, so a
//! server that can't (Folia has neither `tick` nor `save-all`) or won't (`connection-throttle`, a plugin that
//! wants nobody back so soon) is built all the same, and whoever builds is told. Vanilla and Fabric unload a player's chunks as soon as it leaves,
//! so there a second visit would leave nothing.

use super::{CONTROL_TIMEOUT, WARMUP_IDLE, ms_since};
use crate::boot;
use crate::console::strip_ansi;
use crate::mc::join::{self, Dwell, JOIN_TIMEOUT, JoinError, JoinReport, MIN_PROTOCOL, WARMUP_PLAYER};
use crate::recipe::{PropertyValue, ServerType};
use crate::resolved::ResolvedRecipe;
use crate::vm::VmHandle;
use crate::vsock::Control;
use crate::{PropelError, Result};
use propel_proto::api::BuildPhase;
use propel_proto::control::{ForgetPlayerResult, Op};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a build waits, after a visit, for Paper to log the player leaving (it has saved the player's
/// files by then, so removing them now is final).
const LEFT_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// Paper keeps a leaving player's chunks for 10 s (200 ticks) unless it is configured otherwise, then
/// unloads and saves them.
const UNLOAD_TICKS: u32 = 300;
/// The most each `tick` command of [`unload`] takes.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });
/// The most a save takes. A server that still saves when the snapshot is taken goes on with it in every
/// restore, before it does anything else.
const SAVE_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// The fix a failed warmup join names.
const TURN_OFF: &str = "set `warmup_join = false` under [snapshot] to build without it";

/// A running server and the build that prepares it.
pub(super) struct Host<'a> {
    pub vm: &'a VmHandle,
    pub ctl: &'a mut Control,
    pub recipe: &'a ResolvedRecipe,
    pub progress: &'a mut dyn FnMut(BuildPhase, String),
}

/// A visit that wasn't one: the server didn't let the player in.
struct Missed {
    why: JoinError,
    /// What it logged meanwhile.
    log: Vec<String>,
}

/// Both visits, and what each step took in `timings`. None to a server older than the join client.
pub(super) fn before_snapshot(mut host: Host<'_>, timings: &mut BTreeMap<String, f64>) -> Result<()> {
    let t = Instant::now();
    let Some(protocol) = host.protocol()? else {
        return Ok(());
    };
    let first = host.first_visit(protocol)?;
    timings.insert("warmup_join_play".to_owned(), first.play_ms);
    timings.insert("warmup_join".to_owned(), ms_since(t));

    let t = Instant::now();
    host.say(format!(
        "running {UNLOAD_TICKS} ticks at once, so {WARMUP_PLAYER}'s chunks unload"
    ));
    let kept = unload(&host.vm.vsock())?;
    timings.insert("warmup_join_unload".to_owned(), ms_since(t));
    if let Some(why) = kept {
        host.lose(format!(
            "{WARMUP_PLAYER}'s chunks may still be loaded: {why}. Each server started from this snapshot then \
             unloads them itself, and uses more memory for it"
        ));
        return host.forget(&first);
    }
    if !host.recipe.server.kind.keeps_left_chunks() {
        return host.forget(&first);
    }

    let t = Instant::now();
    host.say(format!(
        "{WARMUP_PLAYER} comes again, so the chunks around the spawn are loaded"
    ));
    let again = host.visit(protocol, join::again_dwell(first.chunks))?;
    // Whatever came of it: once the server has saved, it is done with the player, whose files go next.
    let unsaved = save(&host.vm.vsock())?;
    if let Err(m) = &again {
        host.lose(format!(
            "{WARMUP_PLAYER} couldn't come again: {}. The first player on each server started from this \
             snapshot waits a little longer",
            m.why
        ));
    } else if let Some(why) = unsaved {
        host.lose(format!("{WARMUP_PLAYER}'s chunks may not be saved: {why}"));
    }
    host.forget(&first)?;
    if again.is_ok() {
        timings.insert("warmup_join_again".to_owned(), ms_since(t));
    }
    Ok(())
}

/// One visit at the end of a bake that keeps its world, for the chunks. Returns whether there was one.
pub(super) fn before_bake_ends(mut host: Host<'_>) -> Result<bool> {
    let Some(protocol) = host.protocol()? else {
        return Ok(false);
    };
    let joined = host.first_visit(protocol)?;
    host.forget(&joined)?;
    Ok(true)
}

impl Host<'_> {
    fn say(&mut self, what: String) {
        (self.progress)(BuildPhase::Warmup, what);
    }

    /// Something the snapshot does without, for whoever builds and for the daemon's log.
    fn lose(&mut self, what: String) {
        crate::logln!("build: {what}");
        self.say(what);
    }

    /// The server's protocol, or `None` (and a progress line) if it predates the join client.
    fn protocol(&mut self) -> Result<Option<i32>> {
        let protocol = match &self.vm.slp {
            Some(s) => s.protocol,
            None => {
                crate::mc::slp::ping(self.vm.direct, CONTROL_TIMEOUT)
                    .map_err(|e| failure(&format!("the server list ping failed: {e}"), Vec::new()))?
                    .protocol
            }
        };
        // A protocol number no VarInt can carry is no protocol this client speaks.
        let protocol = i32::try_from(protocol).unwrap_or(-1);
        if protocol < MIN_PROTOCOL {
            self.say(format!(
                "warmup join skipped: protocol {protocol} predates Minecraft 1.20.5"
            ));
            return Ok(None);
        }
        Ok(Some(protocol))
    }

    /// The visit that is a must.
    fn first_visit(&mut self, protocol: i32) -> Result<JoinReport> {
        let dwell = first_dwell(&self.recipe.server.kind, &self.recipe.properties);
        let visit = self.visit(protocol, dwell)?;
        visit.map_err(|m| failure(&m.why.to_string(), m.log))
    }

    /// One offline join of [`WARMUP_PLAYER`] into Play ([`join::join`]), until Paper logged that it left.
    fn visit(&mut self, protocol: i32, dwell: Dwell) -> Result<std::result::Result<JoinReport, Missed>> {
        boot::stop_checkpoint("before a warmup join")?;
        self.say(format!("warmup join as {WARMUP_PLAYER} (protocol {protocol})"));
        let from = self.ctl.drain_logs(0, CONTROL_TIMEOUT, |_| Ok(()))?;
        let joined = match join::join(self.vm.direct, protocol, WARMUP_PLAYER, JOIN_TIMEOUT, dwell) {
            Ok(j) => j,
            Err(why) => {
                let log = self.log_since(from);
                return Ok(Err(Missed { why, log }));
            }
        };
        self.say(format!(
            "joined in {:.0} ms, stayed {:.1} s for {} chunks; waiting for {WARMUP_PLAYER} to leave",
            joined.play_ms,
            (joined.total_ms - joined.play_ms) / 1e3,
            joined.chunks
        ));
        // Paper saves the player's files before it logs the departure.
        let left = format!("{WARMUP_PLAYER} left the game");
        let deadline = Instant::now() + LEFT_TIMEOUT;
        let mut at = from;
        let mut gone = false;
        loop {
            boot::stop_checkpoint("during the warmup join")?;
            at = self.ctl.drain_logs(at, CONTROL_TIMEOUT, |l| {
                gone |= strip_ansi(&l.text).contains(&left);
                Ok(())
            })?;
            if gone {
                return Ok(Ok(joined));
            }
            if Instant::now() >= deadline {
                let what = format!("Paper didn't log \"{left}\" within {} s", LEFT_TIMEOUT.as_secs());
                return Err(failure(&what, self.log_since(from)));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Removes the player's files and usercache entries in the guest.
    fn forget(&mut self, joined: &JoinReport) -> Result<()> {
        let forgot: ForgetPlayerResult = self
            .ctl
            .call(
                Op::ForgetPlayer {
                    level: crate::recipe::level_name(&self.recipe.properties),
                    uuid: joined.uuid.clone(),
                    name: WARMUP_PLAYER.to_owned(),
                },
                CONTROL_TIMEOUT,
            )
            .map_err(|e| {
                let what = format!("removing {WARMUP_PLAYER}'s files failed: {e}");
                failure(&what, Vec::new())
            })?;
        self.say(if forgot.removed.is_empty() {
            format!("{WARMUP_PLAYER} left nothing")
        } else {
            format!("removed what {WARMUP_PLAYER} left: {}", forgot.removed.join(", "))
        });
        Ok(())
    }

    /// The end of the server's log from `from` on.
    fn log_since(&mut self, from: u64) -> Vec<String> {
        let mut tail = Vec::new();
        let _ = self.ctl.drain_logs(from, CONTROL_TIMEOUT, |l| {
            tail.push(strip_ansi(&l.text));
            Ok(())
        });
        tail.split_off(tail.len().saturating_sub(boot::TAIL_LINES))
    }
}

/// The first visit's stay: for the chunks around the spawn ([`join::FIRST_DWELL`]), or all there are with a
/// small `view-distance`. Paper and its forks send those up to one further than it, but 81 at most to a
/// client that doesn't say how far it sees, as ours. Other servers send too few to wait for (Fabric 9).
fn first_dwell(kind: &ServerType, properties: &BTreeMap<String, PropertyValue>) -> Dwell {
    let distance = properties.get("view-distance").map(ToString::to_string);
    let sent = match distance.and_then(|d| d.trim().parse::<i64>().ok()) {
        _ if !kind.paper_family() => 0,
        Some(..3) => 49,
        _ => 81,
    };
    join::FIRST_DWELL.with_at_most(sent)
}

fn failure(what: &str, log_tail: Vec<String>) -> PropelError {
    PropelError::BootFailed {
        message: format!("snapshot.warmup_join: {what}; {TURN_OFF}"),
        log_tail,
    }
}

/// Has the server unload and save what a visit loaded, now and not 10 s later. What kept it from it is
/// returned.
fn unload(uds: &Path) -> Result<Option<String>> {
    let sprint = ask(
        uds,
        &format!("tick sprint {UNLOAD_TICKS}"),
        "Sprint completed",
        UNLOAD_TIMEOUT,
    )?;
    // Whatever came of it: a server that still sprinted would do so in every restore.
    let stop = ask(
        uds,
        "tick sprint stop",
        "Interrupted the current tick sprint|No tick sprint in progress",
        UNLOAD_TIMEOUT,
    )?;
    match sprint.or(stop) {
        Some(why) => Ok(Some(why)),
        None => save(uds),
    }
}

/// Has the server save its worlds, to the end. What kept it from it is returned.
fn save(uds: &Path) -> Result<Option<String>> {
    ask(uds, "save-all flush", "Saved the game", SAVE_TIMEOUT)
}

/// Runs the console `line` until the server answers with `done`, and returns `None`; or why it didn't.
fn ask(uds: &Path, line: &str, done: &str, timeout: Duration) -> Result<Option<String>> {
    boot::stop_checkpoint("after the warmup join")?;
    // At the start of a message: a plugin may log such words in the middle of one.
    let unknown = "(?:^|: )(?:Unknown or incomplete command|Unknown command|Incorrect argument)";
    let done = regex::Regex::new(done).map_err(PropelError::internal)?;
    let answer = regex::Regex::new(&format!("{done}|{unknown}")).map_err(PropelError::internal)?;
    let said = crate::vsock::console_exec(uds, line, Some(&answer), WARMUP_IDLE, timeout);
    Ok(match said {
        Ok(x) if x.lines.last().is_some_and(|l| done.is_match(l)) => None,
        Ok(_) => Some(format!("the server doesn't know `{line}`")),
        Err(PropelError::ExpectNotMatched { .. }) => Some(format!(
            "the server wasn't done with `{line}` after {} s",
            timeout.as_secs()
        )),
        Err(e) => Some(format!("`{line}` failed: {e}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_visit_waits_for_no_more_chunks_than_the_server_sends() {
        use PropertyValue::{Int, String};
        let wants = |kind: ServerType, distance: Option<PropertyValue>| {
            let distance = distance.map(|d| ("view-distance".to_owned(), d));
            first_dwell(&kind, &distance.into_iter().collect()).chunks
        };
        for (distance, chunks) in [
            (None, 65),
            (Some(Int(10)), 65),
            (Some(Int(3)), 65),
            (Some(Int(2)), 49),
            (Some(String("2".into())), 49),
            (Some(String("far".into())), 65),
        ] {
            assert_eq!(wants(ServerType::Paper, distance.clone()), chunks, "{distance:?}");
        }
        for (kind, chunks) in [
            (ServerType::Purpur, 65),
            (ServerType::Folia, 65),
            (ServerType::Fabric, 0),
            (ServerType::Vanilla, 0),
        ] {
            assert_eq!(wants(kind, None), chunks);
        }
    }
}
