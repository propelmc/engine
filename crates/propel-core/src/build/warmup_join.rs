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
//! All of it only spares each server something, so a server that can't is built all the same, and whoever builds
//! is told. Of the rest that goes for each step (Folia has neither `tick` nor `save-all`). Of the visit itself too
//! ([`Visit::Failed`]), as it needs to know Minecraft's protocol ([`crate::mc::join`]), and a version to come may
//! have another one; but not where the recipe asks for it itself (`warmup_join = true`), nor for a server that ended
//! or doesn't answer any more ([`Host::answers`]): then the build fails.
//!
//! What a visit that failed has left may not get into a snapshot. Nothing is left where the server itself turned the
//! player away before it was in the world ([`JoinError::is_turned_away`]): no chunks were loaded for it and nothing
//! was saved, and its connection is gone. After any other failure that can't be told from outside
//! ([`Miss::is_clean`]): the player may still be in the world, or a plugin still at work on it. So whoever has the
//! server ends it and starts it again, without a visit.

use super::{CONTROL_TIMEOUT, WARMUP_IDLE, ms_since};
use crate::boot;
use crate::console::strip_ansi;
use crate::manifest::Manifest;
use crate::mc::join::{self, Dwell, JOIN_TIMEOUT, JoinError, JoinReport, MIN_PROTOCOL, WARMUP_PLAYER};
use crate::recipe::{PropertyValue, ServerType};
use crate::resolved::ResolvedRecipe;
use crate::vm::VmHandle;
use crate::vsock::Control;
use crate::{PropelError, Result};
use propel_proto::api::{BuildPhase, WarmupJoin};
use propel_proto::control::{ForgetPlayerResult, HOLD_TIMEOUT, HoldChunksResult, Op};
use serde_json::{Map, Value, json};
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
/// How long a server has to answer after a visit that failed.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// What [`patience`] calls the wait for the player to leave.
const LEAVES: &str = "leaves";
/// The fix a failed warmup join names.
const TURN_OFF: &str = "set `warmup_join = false` under [snapshot] to build without it";
/// How much of a server's reason is told: a plugin's may be a page.
const REASON_CHARS: usize = 300;
/// What a console says to a command that the server doesn't know. At the start of a message: a plugin may log such
/// words in the middle of one.
const UNKNOWN: &str = "(?:^|: )(?:Unknown or incomplete command|Unknown command|Incorrect argument)";

/// What Paper's watchdog logs, with a dump of what the main thread is at, once that has stood still for 10 s.
const STANDS_STILL: &str = "The server has not responded for";

/// The key in a manifest's `extra` of what there is to say of the join ([`WarmupJoin`]).
const KEY: &str = "warmup_join";

/// What `m` says of its warmup join.
pub fn said(m: &Manifest) -> WarmupJoin {
    let said = m.extra.get(KEY).cloned();
    said.and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Has `extra`, a manifest's, say `what`.
pub(super) fn say(extra: &mut Map<String, Value>, what: &WarmupJoin) {
    if *what == WarmupJoin::default() {
        extra.remove(KEY);
    } else {
        extra.insert(KEY.to_owned(), json!(what));
    }
}

/// What is said of a snapshot whose server had no visit: it failed for `why`, or none was tried, as the one in the
/// last whole build failed for it.
pub(super) fn missing(why: &str, was_tried: bool) -> WarmupJoin {
    let reason = if was_tried { "failed" } else { "failed_before" };
    let (what, log) = if was_tried {
        ("the warmup join failed", " (more in the snapshot's boot.log)")
    } else {
        let what =
            "there was no warmup join, as it failed in the last whole build (`build --force` tries it again)";
        (what, "")
    };
    WarmupJoin {
        problem: Some(format!(
            "{what}, so the first player on each server started from this snapshot waits some seconds longer: \
             {why}{log}. If that is fine, set `warmup_join = false` under [snapshot]"
        )),
        reason: Some(reason.to_owned()),
        detail: Some(why.to_owned()),
        required: false,
    }
}

/// What became of a visit.
#[derive(Debug, Default)]
pub(super) enum Visit {
    /// There was to be none, or the server is older than the join client.
    #[default]
    None,
    Made,
    /// It failed, and the build does without.
    Failed(Miss),
}

#[derive(Debug)]
pub(super) struct Miss {
    /// What happened, in one line.
    pub why: String,
    /// The error of a build that doesn't do without.
    pub error: PropelError,
    /// Whether the server is as if nobody had tried.
    pub is_clean: bool,
    /// The server says itself that its main thread stood still meanwhile. That it goes on now is luck.
    stood_still: bool,
}

impl Miss {
    /// The end of what the server logged since the visit began.
    pub fn log_tail(&self) -> &[String] {
        match &self.error {
            PropelError::BootFailed { log_tail, .. } => log_tail,
            _ => &[],
        }
    }

    /// The error, whose log says that its lines are the server's.
    fn into_error(mut self) -> PropelError {
        if let PropelError::BootFailed { log_tail, .. } = &mut self.error {
            for l in log_tail {
                l.insert_str(0, boot::OF_SERVER);
            }
        }
        self.error
    }

    /// Writes that to the daemon's log, as `whose` goes.
    pub fn log(&self, whose: &str) {
        for l in self.log_tail() {
            crate::logln!("build: {whose}: {l}");
        }
    }
}

/// Why there was no visit.
enum Fault {
    /// It has no part in that: the build was stopped, or the guest doesn't answer.
    Other(PropelError),
    Visit(Miss),
}

impl From<PropelError> for Fault {
    fn from(e: PropelError) -> Fault {
        Fault::Other(e)
    }
}

/// What `e` says to a build that goes on. If it is of a visit ([`fault`]), there is nothing to fix for that.
pub(super) fn without_the_fix(e: &PropelError) -> String {
    e.bare_message().replace(&format!("; {TURN_OFF}"), "")
}

/// `is_clean` as in [`Miss`], if the server answers.
fn fault(what: &str, log_tail: Vec<String>, is_clean: bool) -> Fault {
    let why = one_line(what);
    Fault::Visit(Miss {
        error: PropelError::BootFailed {
            message: format!("snapshot.warmup_join: {why}; {TURN_OFF}"),
            log_tail,
        },
        why,
        is_clean,
        stood_still: false,
    })
}

/// `what` without line breaks, Minecraft's colour codes and a full stop at its end, and not too long.
fn one_line(what: &str) -> String {
    let mut plain = String::new();
    let mut chars = what.chars();
    while let Some(c) = chars.next() {
        if c == '\u{a7}' {
            chars.next();
        } else {
            plain.push(c);
        }
    }
    let line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    // Words of ours follow. Three dots are the server's.
    let line = match line.strip_suffix('.') {
        Some(rest) if !rest.ends_with('.') => rest,
        _ => &line,
    };
    match line.char_indices().nth(REASON_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_owned(),
    }
}

/// What a server says when it is asked for something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Yes,
    /// It says something, but whether to that nobody knows.
    Unclear,
    No,
}

/// How long to wait for what a server says to the console `line`, or to its player leaving ([`LEAVES`]): `limit`, or
/// less in a test whose server never says it ([`tests::NEVER`]).
fn patience(line: &str, limit: Duration) -> Duration {
    #[cfg(test)]
    if let Some(short) = tests::NEVER.with_borrow(|n| n.get(line).copied()) {
        return short;
    }
    let _ = line;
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
pub(super) fn before_snapshot(mut host: Host<'_>, timings: &mut BTreeMap<String, f64>) -> Result<Visit> {
    let mut took = BTreeMap::new();
    match host.all(&mut took) {
        Ok(false) => Ok(Visit::None),
        Ok(true) => {
            timings.extend(took);
            Ok(Visit::Made)
        }
        Err(e) => host.missed(e),
    }
}

/// One visit at the end of a bake that keeps its world, for the chunks.
pub(super) fn before_bake_ends(mut host: Host<'_>) -> Result<Visit> {
    let visited = host
        .visit(false)
        .and_then(|v| v.map(|(joined, _)| host.forget(&joined.uuid)).transpose());
    match visited {
        Ok(None) => Ok(Visit::None),
        Ok(Some(())) => Ok(Visit::Made),
        Err(e) => host.missed(e),
    }
}

impl Host<'_> {
    /// [`before_snapshot`]; whether there was a visit.
    fn all(&mut self, timings: &mut BTreeMap<String, f64>) -> std::result::Result<bool, Fault> {
        let t = Instant::now();
        let Some((joined, held_ms)) = self.visit(self.recipe.server.kind.holds_chunks())? else {
            return Ok(false);
        };
        timings.insert("warmup_join_play".to_owned(), joined.play_ms);
        timings.insert("warmup_join".to_owned(), ms_since(t));
        timings.extend(held_ms.map(|ms| ("warmup_join_hold".to_owned(), ms)));

        let t = Instant::now();
        self.say(format!(
            "running {UNLOAD_TICKS} ticks at once, so {WARMUP_PLAYER}'s chunks unload"
        ));
        let kept = unload(&self.vm.vsock())?;
        timings.insert("warmup_join_unload".to_owned(), ms_since(t));
        if let Some(why) = kept {
            self.lose(format!(
                "{WARMUP_PLAYER}'s chunks may still be loaded: {why}. Each server started from this snapshot then \
                 unloads them itself, and uses more memory for it"
            ));
        }
        self.forget(&joined.uuid)?;
        Ok(true)
    }

    /// What a build does about a visit that failed: it does without, unless the recipe asks for the visit itself or
    /// the server isn't there any more.
    fn missed(&mut self, e: Fault) -> Result<Visit> {
        let mut miss = match e {
            Fault::Other(e) => return Err(e),
            Fault::Visit(miss) => miss,
        };
        if self.recipe.snapshot.warmup_join_required {
            return Err(miss.into_error());
        }
        let answer = if miss.stood_still {
            Answer::No
        } else {
            self.answers()?
        };
        if answer == Answer::No {
            // The error has it too, but the terminal shows only its message.
            miss.log("the server that no longer answers");
            return Err(miss.into_error());
        }
        let uuid = join::uuid_string(&join::offline_uuid(WARMUP_PLAYER));
        miss.is_clean = miss.is_clean && answer == Answer::Yes && self.forget(&uuid).is_ok();
        self.lose(format!("the warmup join failed: {}", miss.why));
        Ok(Visit::Failed(miss))
    }

    /// Whether the server still answers a status ping, if it did before, and its console, which is its main thread's
    /// to read. A plugin may have a `list` of its own, in any language. But where nothing comes at all, or Paper says
    /// that its main thread stands still, there is nobody.
    fn answers(&mut self) -> Result<Answer> {
        boot::stop_checkpoint("after the warmup join")?;
        if self.vm.slp.is_some() && crate::mc::slp::ping(self.vm.direct, ANSWER_TIMEOUT).is_err() {
            return Ok(Answer::No);
        }
        let known = regex::Regex::new(&format!("players online|{UNKNOWN}")).map_err(PropelError::internal)?;
        let uds = self.vm.vsock();
        let within = patience("list", ANSWER_TIMEOUT);
        let said = crate::vsock::console_exec(&uds, "list", Some(&known), WARMUP_IDLE, within);
        let stands_still = |l: &String| l.contains(STANDS_STILL);
        Ok(match said {
            Ok(_) => Answer::Yes,
            Err(PropelError::ExpectNotMatched { lines, .. })
                if !lines.is_empty() && !lines.iter().any(stands_still) =>
            {
                Answer::Unclear
            }
            Err(_) => Answer::No,
        })
    }

    fn say(&mut self, what: String) {
        (self.progress)(BuildPhase::Warmup, what);
    }

    /// Something the snapshot does without, for whoever builds and for the daemon's log.
    fn lose(&mut self, what: String) {
        crate::logln!("build: {what}");
        self.say(what);
    }

    /// The server's protocol, or `None` (and a progress line) if it predates the join client.
    fn protocol(&mut self) -> std::result::Result<Option<i32>, Fault> {
        let protocol = match &self.vm.slp {
            Some(s) => s.protocol,
            None => {
                crate::mc::slp::ping(self.vm.direct, CONTROL_TIMEOUT)
                    .map_err(|e| fault(&format!("the server list ping failed: {e}"), Vec::new(), true))?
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
    /// `None`: the server is too old.
    fn visit(&mut self, hold: bool) -> std::result::Result<Option<(JoinReport, Option<f64>)>, Fault> {
        let Some(protocol) = self.protocol()? else {
            return Ok(None);
        };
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
        let joined =
            joined.map_err(|why: JoinError| self.failed(from, &why.to_string(), why.is_turned_away()))?;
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
        // Paper saves the player's files before it logs the departure. A plugin may keep that line back, but not the
        // one that the connection is gone. The server saves and forgets the player right after that one.
        let left = format!("{WARMUP_PLAYER} left the game");
        let cut = format!("{WARMUP_PLAYER} lost connection");
        let limit = patience(LEAVES, LEFT_TIMEOUT);
        let deadline = Instant::now() + limit;
        let mut at = from;
        let (mut gone, mut is_cut) = (false, false);
        loop {
            boot::stop_checkpoint("during the warmup join")?;
            let was_cut = is_cut;
            at = self.ctl.drain_logs(at, CONTROL_TIMEOUT, |l| {
                let line = strip_ansi(&l.text);
                gone |= line.contains(&left);
                is_cut |= line.contains(&cut);
                Ok(())
            })?;
            if gone || was_cut && self.is_empty() {
                return Ok(Some((joined, held_ms)));
            }
            if Instant::now() >= deadline {
                let what = format!("Paper didn't log \"{left}\" within {} s", limit.as_secs());
                return Err(self.failed(from, &what, false));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Removes the files and usercache entries of the player `uuid` in the guest.
    fn forget(&mut self, uuid: &str) -> std::result::Result<(), Fault> {
        let forgot: ForgetPlayerResult = self
            .ctl
            .call(
                Op::ForgetPlayer {
                    level: crate::recipe::level_name(&self.recipe.properties),
                    uuid: uuid.to_owned(),
                    name: WARMUP_PLAYER.to_owned(),
                },
                CONTROL_TIMEOUT,
            )
            .map_err(|e| {
                let what = format!("removing {WARMUP_PLAYER}'s files failed: {e}");
                fault(&what, Vec::new(), false)
            })?;
        self.say(if forgot.removed.is_empty() {
            format!("{WARMUP_PLAYER} left nothing")
        } else {
            format!("removed what {WARMUP_PLAYER} left: {}", forgot.removed.join(", "))
        });
        Ok(())
    }

    /// Whether the server says that nobody is on it. Its main thread does, between two ticks, so it is done with
    /// whoever left before.
    fn is_empty(&self) -> bool {
        let nobody = regex::Regex::new("There are 0 of a max of ").expect("a literal");
        let within = Duration::from_secs(1);
        crate::vsock::console_exec(&self.vm.vsock(), "list", Some(&nobody), within, within).is_ok()
    }

    /// The visit that began at `from` in the server's log failed.
    fn failed(&mut self, from: u64, what: &str, is_clean: bool) -> Fault {
        let mut tail = Vec::new();
        let _ = self.ctl.drain_logs(from, CONTROL_TIMEOUT, |l| {
            tail.push(strip_ansi(&l.text));
            Ok(())
        });
        let stood_still = tail.iter().any(|l| l.contains(STANDS_STILL));
        let tail = tail.split_off(tail.len().saturating_sub(boot::TAIL_LINES));
        let how = if stood_still {
            ", as the server's main thread stood still (the daemon's log says where)"
        } else {
            ""
        };
        match fault(&format!("{what}{how}"), tail, is_clean) {
            Fault::Visit(miss) => Fault::Visit(Miss { stood_still, ..miss }),
            other => other,
        }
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
    let timeout = patience(line, timeout);
    let done = regex::Regex::new(done).map_err(PropelError::internal)?;
    let answer = regex::Regex::new(&format!("{done}|{UNKNOWN}")).map_err(PropelError::internal)?;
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
    use std::cell::RefCell;

    thread_local! {
        /// What the fake server that this thread builds with never says, and how long it is waited for all the same.
        /// All else has the real limits, as a busy machine needs longer than that.
        pub static NEVER: RefCell<BTreeMap<&'static str, Duration>> = const { RefCell::new(BTreeMap::new()) };
    }

    /// The server that starts now logs `on_leaving` when its player left, and `how` changes what it answers
    /// (`propel_guest_init::testkit`).
    #[cfg(unix)]
    pub fn server_starts(on_leaving: Option<&str>, how: Option<&str>) {
        // Of these something else is to be seen before the wait is over.
        const A_WHILE: Duration = Duration::from_secs(5);
        const SHORT: Duration = Duration::from_secs(1);
        let mut never = BTreeMap::new();
        match how {
            Some("silent") => never.extend([
                ("tick sprint 300", SHORT),
                ("tick sprint stop", SHORT),
                ("list", SHORT),
            ]),
            Some("stuck") => never.extend([("tick sprint 300", SHORT)]),
            Some("hung") => never.extend([("list", SHORT)]),
            Some("own-list") => never.extend([("list", A_WHILE)]),
            _ => {}
        }
        match on_leaving {
            None => never.extend([(LEAVES, SHORT)]),
            Some(l) if l.contains("left the game") => {}
            // Its `list` says the rest.
            Some(l) if l.contains("lost connection") && !never.contains_key("list") => {}
            Some(_) => never.extend([(LEAVES, A_WHILE)]),
        }
        NEVER.set(never);
    }

    /// A plugin's reason may be a page in colours.
    #[test]
    fn a_reason_is_told_in_one_short_line() {
        assert_eq!(one_line("\u{a7}c\u{a7}lNo\n  \tentry\u{a7}"), "No entry");
        assert_eq!(one_line("connect with Velocity.\n"), "connect with Velocity");
        assert_eq!(one_line("wait..."), "wait...");
        let long = one_line(&"\u{e4}".repeat(REASON_CHARS + 1));
        assert_eq!(long.chars().count(), REASON_CHARS + 1);
        assert!(long.ends_with("\u{e4}…"));
        assert_eq!(one_line(&"x".repeat(REASON_CHARS)).len(), REASON_CHARS);
    }

    /// Manifests of snapshots with the join, and those made before there was anything to say, have no word of it.
    #[test]
    fn a_manifest_says_only_what_is_not_as_usual() {
        let mut extra = Map::new();
        say(&mut extra, &WarmupJoin::default());
        assert!(extra.is_empty());
        let what = WarmupJoin {
            problem: Some("no".into()),
            ..WarmupJoin::default()
        };
        say(&mut extra, &what);
        assert_eq!(
            Value::Object(extra.clone()),
            json!({ "warmup_join": { "problem": "no" } })
        );
        say(&mut extra, &WarmupJoin::default());
        assert!(extra.is_empty());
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
