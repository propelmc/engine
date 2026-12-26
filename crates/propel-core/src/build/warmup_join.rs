//! `snapshot.warmup_join`: before the snapshot a throwaway player ([`WARMUP_PLAYER`]) visits the server, so
//! that no restored one meets its first ([`before_snapshot`]):
//!
//! 1. The server loads and compiles the code of a join.
//! 2. While the player is there, Paper and Purpur are told to keep the chunks around it and the spawn loaded
//!    when it leaves ([`Op::HoldChunks`]): whoever logs in waits for those where it comes in, whose loading
//!    Paper looks at once a tick. They don't tick, so a restored server that nobody joins never writes to
//!    them.
//! 3. The other chunks it leaves behind, often just generated, Paper unloads and saves 10 s later. Each
//!    restored server would do that again, in CPU time, and in memory of its own for each page it writes, so
//!    the server does it now ([`unload`]).
//!
//! Only the visit is a must. What the rest would have done, each server without it does itself, so a server
//! that can't (Folia has neither `tick` nor `save-all`) is built all the same, and whoever builds is told.

use super::{CONTROL_TIMEOUT, WARMUP_IDLE, ms_since};
use crate::boot;
use crate::console::strip_ansi;
use crate::mc::join::{self, Dwell, JOIN_TIMEOUT, JoinReport, MIN_PROTOCOL, WARMUP_PLAYER};
use crate::recipe::{PropertyValue, ServerType};
use crate::resolved::ResolvedRecipe;
use crate::vm::VmHandle;
use crate::vsock::Control;
use crate::{PropelError, Result};
use propel_proto::api::BuildPhase;
use propel_proto::control::{ForgetPlayerResult, HOLD_TIMEOUT, HoldChunksResult, Op};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a build waits, after a visit, for Paper to log the player leaving (it has saved the player's
/// files by then, so removing them now is final).
const LEFT_TIMEOUT: Duration = Duration::from_secs(10);
/// Paper keeps a leaving player's chunks for 10 s (200 ticks) unless it is configured otherwise, then
/// unloads and saves them.
const UNLOAD_TICKS: u32 = 300;
/// Whoever logs in waits for the chunks up to this far from where it will stand. More of them loaded would
/// only make the build take longer: the server hasn't sent the player all of those yet, so it generates them.
const HOLD_RADIUS: u32 = 3;
/// The most each `tick` command of [`unload`] takes.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// The most a save takes. A server that still saves when the snapshot is taken goes on with it in every
/// restore, before it does anything else.
const SAVE_TIMEOUT: Duration = Duration::from_secs(60);
/// The fix a failed warmup join names.
const TURN_OFF: &str = "set `warmup_join = false` under [snapshot] to build without it";

/// `limit`, which a test may cut short ([`tests::without_patience`]).
fn patience(limit: Duration) -> Duration {
    #[cfg(test)]
    if tests::HAS_NONE.get() {
        return Duration::from_secs(1);
    }
    limit
}

/// A running server and the build that prepares it.
pub(super) struct Host<'a> {
    pub vm: &'a VmHandle,
    pub ctl: &'a mut Control,
    pub recipe: &'a ResolvedRecipe,
    pub progress: &'a mut dyn FnMut(BuildPhase, String),
}

/// The visit and what follows, and what each step took in `timings`. None to a server older than the join client.
pub(super) fn before_snapshot(mut host: Host<'_>, timings: &mut BTreeMap<String, f64>) -> Result<()> {
    let t = Instant::now();
    let Some(protocol) = host.protocol()? else {
        return Ok(());
    };
    let (joined, held_ms) = host.visit(protocol, host.recipe.server.kind.holds_chunks())?;
    timings.insert("warmup_join_play".to_owned(), joined.play_ms);
    timings.insert("warmup_join".to_owned(), ms_since(t));
    timings.extend(held_ms.map(|ms| ("warmup_join_hold".to_owned(), ms)));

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
    }
    host.forget(&joined)
}

/// One visit at the end of a bake that keeps its world, for the chunks. Returns whether there was one.
pub(super) fn before_bake_ends(mut host: Host<'_>) -> Result<bool> {
    let Some(protocol) = host.protocol()? else {
        return Ok(false);
    };
    let (joined, _) = host.visit(protocol, false)?;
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

    /// One offline join of [`WARMUP_PLAYER`] into Play ([`join::join`]), until Paper logged that it left. With
    /// `hold`, the chunks where players come in stay loaded; how many milliseconds that took, if it worked.
    fn visit(&mut self, protocol: i32, hold: bool) -> Result<(JoinReport, Option<f64>)> {
        boot::stop_checkpoint("before a warmup join")?;
        self.say(format!("warmup join as {WARMUP_PLAYER} (protocol {protocol})"));
        let from = self.ctl.drain_logs(0, CONTROL_TIMEOUT, |_| Ok(()))?;
        let dwell = dwell(&self.recipe.server.kind, &self.recipe.properties);
        let mut held = None;
        let before_it_leaves = || held = hold.then(|| hold_chunks(self.ctl));
        let joined = join::join(
            self.vm.direct,
            protocol,
            WARMUP_PLAYER,
            JOIN_TIMEOUT,
            dwell,
            before_it_leaves,
        );
        let joined = joined.map_err(|why| failure(&why.to_string(), self.log_since(from)))?;
        let held_ms = match held {
            Some(Err(why)) => {
                self.lose(format!(
                    "the chunks around the spawn may not stay loaded: {why}. The first player on each server \
                     started from this snapshot waits a little longer"
                ));
                None
            }
            Some(Ok(ms)) => Some(ms),
            None => None,
        };
        self.say(format!(
            "joined in {:.0} ms, stayed {:.1} s for {} chunks; waiting for {WARMUP_PLAYER} to leave",
            joined.play_ms,
            (joined.total_ms - joined.play_ms) / 1e3,
            joined.chunks
        ));
        // Paper saves the player's files before it logs the departure.
        let left = format!("{WARMUP_PLAYER} left the game");
        let limit = patience(LEFT_TIMEOUT);
        let deadline = Instant::now() + limit;
        let mut at = from;
        let mut gone = false;
        loop {
            boot::stop_checkpoint("during the warmup join")?;
            at = self.ctl.drain_logs(at, CONTROL_TIMEOUT, |l| {
                gone |= strip_ansi(&l.text).contains(&left);
                Ok(())
            })?;
            if gone {
                return Ok((joined, held_ms));
            }
            if Instant::now() >= deadline {
                let what = format!("Paper didn't log \"{left}\" within {} s", limit.as_secs());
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

/// Has the server keep the chunks loaded where players come in; how many milliseconds that took.
fn hold_chunks(ctl: &mut Control) -> std::result::Result<f64, String> {
    let t = Instant::now();
    let op = Op::HoldChunks {
        player: WARMUP_PLAYER.to_owned(),
        radius: HOLD_RADIUS,
    };
    let held: HoldChunksResult = ctl
        .call(op, HOLD_TIMEOUT + CONTROL_TIMEOUT)
        .map_err(|e| e.to_string())?;
    if held.loaded < held.chunks {
        return Err(format!(
            "only {} of {} are loaded so far",
            held.loaded, held.chunks
        ));
    }
    Ok(ms_since(t))
}

/// The visit's stay: for the chunks around the spawn ([`join::DWELL`]), or all there are with a
/// small `view-distance`. Paper and its forks send those up to one further than it, but 81 at most to a
/// client that doesn't say how far it sees, as ours. Other servers send too few to wait for (Fabric 9).
fn dwell(kind: &ServerType, properties: &BTreeMap<String, PropertyValue>) -> Dwell {
    let distance = properties.get("view-distance").map(ToString::to_string);
    let sent = match distance.and_then(|d| d.trim().parse::<i64>().ok()) {
        _ if !kind.paper_family() => 0,
        Some(..3) => 49,
        _ => 81,
    };
    join::DWELL.with_at_most(sent)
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
    let timeout = patience(timeout);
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
pub(super) mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        pub static HAS_NONE: Cell<bool> = const { Cell::new(false) };
    }

    /// Runs `build` with a second for each step here, if `is_short`: for a server that never does what is waited
    /// for. All others have the real limits, as a busy machine needs longer than that.
    #[cfg(unix)]
    pub fn without_patience<T>(is_short: bool, build: impl FnOnce() -> T) -> T {
        HAS_NONE.set(is_short);
        let r = build();
        HAS_NONE.set(false);
        r
    }

    #[test]
    fn a_visit_waits_for_no_more_chunks_than_the_server_sends() {
        use PropertyValue::{Int, String};
        let wants = |kind: ServerType, distance: Option<PropertyValue>| {
            let distance = distance.map(|d| ("view-distance".to_owned(), d));
            dwell(&kind, &distance.into_iter().collect()).chunks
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
