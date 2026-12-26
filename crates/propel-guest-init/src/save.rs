//! A volume's server saves its world while it runs ([`Save`]): what is said on its console, and by what it is
//! known that the world is on the volume. [`crate::control`] says and reads the lines; nothing here waits.
//!
//! **What doubt there is counts as "not saved".** The host stops the server next, or never starts another one
//! from anything but this world.
//!
//! - Paper and Purpur have the `propel-flush` plugin ([`crate::flush`]). Its own word is enough, and so is its word
//!   that it failed.
//! - If it isn't there (the server doesn't know its command), the server gets its own `save-all flush`. So it does
//!   if the plugin says nothing for a third of the time and the server then answers `list`. Whatever the plugin
//!   still says counts.
//! - Fabric and vanilla get that at once, and their `Saved the game` is enough: the save is over by then. Older
//!   Papers still wrote chunks after that line, so there no file of a world may change for [`QUIET`] after it, and
//!   the server has to answer once more: one that stands still changes no file either.
//! - A server software that says it in other words, or didn't yet: every save writes each world's `level.dat`, and
//!   commands are carried out one after the other. So the server is asked twice. Once one of the `level.dat` that it
//!   wrote was written again, the first save is over (another world's may only be that save's next one); and no file
//!   may change for [`QUIET`] after either.
//!
//! **No save is asked for behind one that may still run**: Paper's watchdog ends a server whose thread is busy for
//! 60 s, and two slow saves are one after the other in the same tick. Commands are carried out in order, so an
//! answer to `list` says that the save before it is over. Where nobody understands the answer, the files of the
//! worlds must have been at rest for [`QUIET`].
//!
//! Without the plugin's word an error in the log since it was asked ends it: the world isn't saved.

use crate::flush::{self, Outcome};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long no file of a world may change, for its save to be over.
pub const QUIET: Duration = Duration::from_secs(5);
/// How often the files of the worlds are looked at, while they count, and the room left on their volume.
pub const LOOK_EVERY: Duration = Duration::from_millis(250);
/// How many levels below the server's directory a world may be (`worlds/survival/nether`).
const DEPTH: usize = 3;
const LEVEL: &str = "level.dat";

/// The files of a server's worlds: when each was written, how long it is, and which file it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Worlds(BTreeMap<PathBuf, (i64, i64, u64, u64)>);

impl Worlds {
    /// Of the server in `dir`: everything in a directory that has a `level.dat`.
    pub fn of(dir: &Path) -> Worlds {
        let mut worlds = Worlds::default();
        worlds.look(dir, DEPTH, false);
        worlds
    }

    fn look(&mut self, dir: &Path, depth: usize, is_world: bool) {
        // What can't be read is as good as a file that is gone: a change.
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let entries: Vec<_> = entries.flatten().collect();
        let is_world = is_world || entries.iter().any(|e| e.file_name() == LEVEL);
        for e in entries {
            // Of a link itself: nothing outside is looked at.
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                if is_world || depth > 0 {
                    self.look(&e.path(), depth.saturating_sub(1), is_world);
                }
            } else if is_world {
                self.0
                    .insert(e.path(), (m.mtime(), m.mtime_nsec(), m.len(), m.ino()));
            }
        }
    }

    fn has_level(&self) -> bool {
        self.0.keys().any(|p| p.ends_with(LEVEL))
    }

    /// The `level.dat` that were written since `before`.
    fn saved_since(&self, before: &Worlds) -> BTreeSet<PathBuf> {
        let levels = self.0.iter().filter(|(p, _)| p.ends_with(LEVEL));
        let written = levels.filter(|(p, now)| before.0.get(*p) != Some(now));
        written.map(|(p, _)| p.clone()).collect()
    }
}

/// What to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Say it on the console.
    Say(String),
    /// The world is saved, all but the `syncfs`.
    Saved(Saved),
    /// It isn't, and no more is coming.
    Failed(String),
}

impl Step {
    pub fn is_last(&self) -> bool {
        !matches!(self, Step::Say(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// When it was, since it was asked for.
    pub at: Duration,
    pub mechanism: &'static str,
    /// Why it wasn't saved in the usual way, in which it was, and what isn't in it.
    pub instead: Option<String>,
}

/// Where a save has got to.
#[derive(Debug)]
enum Stage {
    /// The plugin was asked.
    Plugin,
    /// `save-all flush` was said, if known when the worlds were as in `before`; the second time, once a save had
    /// written the `level.dat` of `first`.
    Asked {
        before: Option<Worlds>,
        first: BTreeSet<PathBuf>,
    },
    /// The server said `Saved the game`, and was asked for its `list`.
    Told { at: Duration },
}

/// The flush plugin of a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plugin {
    /// The server software has none.
    None,
    Asked,
    /// It didn't answer in time, and still may.
    Silent,
    /// The server doesn't know its command.
    Unknown,
}

/// A save under way. Times are since it began.
#[derive(Debug)]
pub struct Save {
    nonce: String,
    plugin: Plugin,
    /// How long the usual answer is waited for.
    patience: Duration,
    timeout: Duration,
    stage: Stage,
    /// Whether `list` was answered, once it was said since the last save that was asked for.
    list: Option<bool>,
    /// Whether the server's answer to `list` is one that is understood.
    knows_list: bool,
    /// The worlds as they are, and since when.
    seen: Option<(Worlds, Duration)>,
    /// What the server logged since `save-all flush` that speaks against it: the first line that says something.
    trouble: Option<String>,
    /// How many `save-all flush` got no `Saved the game` yet.
    unanswered: u32,
    /// The world is saved, but the server may still be at an unanswered one: it isn't stopped in the middle.
    proof: Option<Saved>,
}

impl Save {
    /// One that takes at most `timeout`, and what to say first.
    pub fn begin(has_plugin: bool, timeout: Duration) -> (Save, Vec<String>) {
        let mut save = Save {
            nonce: flush::nonce(),
            plugin: if has_plugin { Plugin::Asked } else { Plugin::None },
            patience: timeout / 3,
            timeout,
            stage: Stage::Plugin,
            list: None,
            knows_list: has_plugin,
            seen: None,
            trouble: None,
            unanswered: 0,
            proof: None,
        };
        let lines = if has_plugin {
            vec![save.flush_command()]
        } else {
            // Before the save, so that its answer comes at once.
            vec![flush::BARRIER.to_owned(), save.ask(None, BTreeSet::new())]
        };
        (save, lines)
    }

    fn flush_command(&self) -> String {
        format!("{} {}", flush::COMMAND, self.nonce)
    }

    fn ask(&mut self, now: Option<(Worlds, Duration)>, first: BTreeSet<PathBuf>) -> String {
        let before = now.as_ref().map(|(w, _)| w.clone());
        self.seen = now;
        self.stage = Stage::Asked { before, first };
        self.list = None;
        self.unanswered += 1;
        flush::SAVE_ALL.to_owned()
    }

    fn say_list(&mut self) -> Step {
        self.list = Some(false);
        let list = match self.plugin {
            Plugin::None => flush::BARRIER,
            _ => flush::OWN_LIST,
        };
        Step::Say(list.to_owned())
    }

    /// The server logged `line`.
    pub fn logged(&mut self, line: &str, now: Duration) -> Option<Step> {
        if self.plugin != Plugin::None {
            match flush::outcome(line, &self.nonce) {
                Some(Outcome::Done) if self.unanswered == 0 => {
                    return Some(Step::Saved(saved(now, "plugin", None)));
                }
                Some(Outcome::Done) => {
                    self.proof.get_or_insert_with(|| saved(now, "plugin", None));
                    return None;
                }
                Some(Outcome::Failed(why)) => {
                    return Some(Step::Failed(format!("the flush plugin failed: {why}")));
                }
                None => {}
            }
        }
        if flush::listed(line) {
            self.knows_list = true;
            self.list = self.list.map(|_| true);
        }
        let is_refused = flush::is_unknown(line, flush::SAVE_ALL) || flush::is_not_saved(line);
        if !matches!(self.stage, Stage::Plugin) && (is_refused || flush::is_error(line)) {
            let trouble = self.trouble.get_or_insert_with(|| flush::plain(line));
            if flush::is_banner(trouble) {
                *trouble = flush::plain(line);
            }
        }
        let is_unknown = flush::is_unknown(line, &self.flush_command());
        match self.stage {
            Stage::Plugin if is_unknown => {
                self.plugin = Plugin::Unknown;
                Some(Step::Say(self.ask(None, BTreeSet::new())))
            }
            Stage::Asked { .. } if flush::saved(line) => {
                self.unanswered -= 1;
                if self.unanswered > 0 {
                    if self.plugin == Plugin::None {
                        self.proof.get_or_insert_with(|| saved(now, "save-all", None));
                    }
                    return None;
                }
                self.stage = Stage::Told { at: now };
                // What it wrote up to here is the save's.
                self.seen = None;
                Some(self.say_list())
            }
            // The plugin may only be slow.
            Stage::Asked { .. } if is_refused && self.plugin != Plugin::Silent => {
                Some(Step::Failed(self.missing()))
            }
            _ => None,
        }
    }

    /// Whether the server still has to answer `list`: it hangs, or is at the save.
    pub fn is_unanswered(&self) -> bool {
        self.knows_list && self.list == Some(false)
    }

    /// Whether [`Save::look`] needs the worlds as they are at `now`.
    pub fn needs_worlds(&self, now: Duration) -> bool {
        match &self.stage {
            _ if self.proof.is_some() => true,
            Stage::Plugin => self.list == Some(true),
            Stage::Asked { before: None, .. } => now >= self.patience,
            Stage::Asked { .. } => true,
            Stage::Told { .. } => self.plugin != Plugin::None || !self.knows_list,
        }
    }

    /// How long until [`Save::look`] may have something new at `now`, if nothing is logged.
    pub fn wait(&self, now: Duration) -> Duration {
        let until = |at: Duration| at.saturating_sub(now);
        let next = match &self.stage {
            _ if self.needs_worlds(now) => LOOK_EVERY,
            Stage::Plugin | Stage::Asked { .. } if self.list.is_none() => until(self.patience),
            _ => until(self.timeout),
        };
        next.min(until(self.timeout))
    }

    /// What follows from the time, and from the worlds as they are where [`Save::needs_worlds`].
    pub fn look(&mut self, worlds: Option<Worlds>, now: Duration) -> Option<Step> {
        debug_assert!(
            worlds.is_none() || self.needs_worlds(now),
            "looked at for nothing"
        );
        if let Some(w) = worlds
            && self.seen.as_ref().is_none_or(|(seen, _)| *seen != w)
        {
            self.seen = Some((w, now));
        }
        let step = self.follows(now);
        if step.is_none() && now >= self.timeout {
            return Some(Step::Failed(self.missing()));
        }
        step
    }

    fn follows(&mut self, now: Duration) -> Option<Step> {
        let seen = self.seen.clone().filter(|_| self.needs_worlds(now));
        let quiet = |(w, since): &(Worlds, Duration)| w.has_level() && now.saturating_sub(*since) >= QUIET;
        let is_still = seen.as_ref().is_some_and(quiet);
        if self.proof.is_some() {
            let is_over = self.unanswered == 0 || is_still || now >= self.timeout;
            return self.proof.take_if(|_| is_over).map(Step::Saved);
        }
        // Nothing can make up for it any more. But the save goes on, and whoever stops the server all the same is
        // better off with the rest of it.
        let is_listed = self.list == Some(true);
        let is_told = matches!(self.stage, Stage::Told { .. }) && is_listed;
        if self.plugin == Plugin::Unknown && self.trouble.is_some() {
            return (is_told || is_still).then(|| Step::Failed(self.missing()));
        }
        let is_quiet = self.trouble.is_none() && is_still;
        // It has done what it was asked for: another save doesn't come behind one that still runs.
        let is_free = is_listed || (!self.knows_list && is_still);
        match &self.stage {
            Stage::Plugin | Stage::Asked { before: None, .. } => {
                if now < self.patience {
                    return None;
                }
                if self.list.is_none() {
                    return Some(self.say_list());
                }
                let (worlds, _) = seen.filter(|_| is_free)?;
                if self.plugin == Plugin::Asked {
                    self.plugin = Plugin::Silent;
                }
                Some(Step::Say(self.ask(Some((worlds, now)), BTreeSet::new())))
            }
            Stage::Asked {
                before: Some(before),
                first,
            } => {
                let (worlds, _) = seen.filter(|_| is_quiet)?;
                let written = worlds.saved_since(before);
                if first.is_empty() && !written.is_empty() {
                    if self.list.is_none() {
                        return Some(self.say_list());
                    }
                    if !is_free {
                        return None;
                    }
                    return Some(Step::Say(self.ask(Some((worlds, now)), written)));
                }
                if first.is_disjoint(&written) {
                    return None;
                }
                let how =
                    "its worlds' files were written for each of two of them, and didn't change any more";
                let instead = self.instead(how, "it was asked", now);
                Some(Step::Saved(saved(now, "save-all", Some(instead))))
            }
            Stage::Told { at } => {
                if self.plugin == Plugin::None {
                    return is_free.then(|| Step::Saved(saved(*at, "save-all", None)));
                }
                let how = "it said `Saved the game`, and its worlds' files didn't change any more";
                let instead = || self.instead(how, "it said so", now.saturating_sub(*at));
                (is_listed && is_quiet).then(|| Step::Saved(saved(*at, "save-all", Some(instead()))))
            }
        }
    }

    /// Why the usual answer didn't come, if it didn't.
    fn problem(&self) -> Option<String> {
        match self.plugin {
            Plugin::None | Plugin::Asked => None,
            Plugin::Silent => Some(format!(
                "the flush plugin said nothing for {} s",
                self.patience.as_secs_f64()
            )),
            Plugin::Unknown => Some(format!(
                "the flush plugin isn't there (the server doesn't know `{}`)",
                flush::COMMAND
            )),
        }
    }

    /// `how` it was saved, as it was when `when` was the case, `ago`.
    fn instead(&self, how: &str, when: &str, ago: Duration) -> String {
        let why = self.problem();
        let why = why.unwrap_or_else(|| format!("the server never said `{}`", flush::SAVED));
        format!(
            "{why}; saved by `{}`: {how}. The volume has the world as it was when {when}, {:.0} s ago",
            flush::SAVE_ALL,
            ago.as_secs_f64()
        )
    }

    /// Why nothing shows that the world is saved.
    fn missing(&self) -> String {
        let within = format!("within {} ms", self.timeout.as_millis());
        let usual = match self.plugin {
            Plugin::None => format!("no `{}` {within}", flush::SAVED),
            Plugin::Asked if self.list == Some(false) => format!(
                "no `{} done {}` {within}, nor an answer to `{}`: the server hangs, or is still saving",
                flush::TAG,
                self.nonce,
                flush::OWN_LIST
            ),
            Plugin::Asked | Plugin::Silent => format!(
                "no `{} done {}` {within} (is the flush plugin loaded?)",
                flush::TAG,
                self.nonce
            ),
            Plugin::Unknown => self.problem().unwrap_or_default(),
        };
        let has_no_world = self.seen.as_ref().is_some_and(|(w, _)| !w.has_level());
        let since = match (&self.stage, &self.trouble) {
            (Stage::Plugin, _) => return usual,
            (_, Some(line)) => format!("the server logged: {line}"),
            _ if has_no_world => format!("no {LEVEL} was found to go by"),
            (Stage::Told { .. }, None) if self.list != Some(true) => {
                format!("it said `{}`, and answered nothing after that", flush::SAVED)
            }
            (Stage::Told { .. }, None) => "its worlds' files went on changing".to_owned(),
            (Stage::Asked { .. }, None) => {
                "its worlds' files weren't written, or went on changing".to_owned()
            }
        };
        format!(
            "{usual}, and after `{}` nothing shows that the world is saved: {since}",
            flush::SAVE_ALL
        )
    }
}

fn saved(at: Duration, mechanism: &'static str, instead: Option<String>) -> Saved {
    Saved {
        at,
        mechanism,
        instead,
    }
}

#[cfg(test)]
mod tests;
