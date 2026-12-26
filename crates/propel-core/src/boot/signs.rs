//! By what a server that starts is taken to be up.
//!
//! Most say so themselves, `Done (12.345s)!`, and with that line nothing else is waited for here. The words
//! are the server software's own, though, so one that never logs them is up as well
//! - once it has answered status pings for [`STEADY`], which [`Asker`] sends beside the wait for the line;
//! - or, if it answers none (`enable-status = false`), once it logged the line of the recipe's `ready` and then
//!   nothing for [`QUIET`], or [`AFTER_LINE`] later whatever it logs. That line alone isn't enough: a plugin
//!   may say that it is ready long before its server is, and a server saved in the middle of its start is no good.

use super::done_secs;
use crate::mc::slp::{self, SlpResult};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a server without a `Done (` line answers every status ping before it is taken to be up. Paper answers
/// a moment before it logs the line, too: what plugins have to do first comes between the two.
pub const STEADY: Duration = Duration::from_secs(5);
/// How long one without that line, which answers no ping, logs nothing after the line of `ready`.
pub const QUIET: Duration = Duration::from_secs(30);
/// How long after that line it is taken to be up although it goes on logging.
pub const AFTER_LINE: Duration = Duration::from_secs(120);
/// Between two pings of an [`Asker`].
const ASK_EVERY: Duration = Duration::from_millis(500);
/// How long one of them may take.
const ASK_TIMEOUT: Duration = Duration::from_secs(1);

/// What made a server count as up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sign {
    /// It logged `Done (`.
    Done,
    /// It answered status pings for [`STEADY`].
    Answers,
    /// It logged the line of `ready`, and nothing spoke against it since.
    Line,
}

impl Sign {
    /// What whoever builds is told, if it wasn't the usual sign.
    pub fn note(self) -> Option<String> {
        let by = match self {
            Sign::Done => return None,
            Sign::Answers => format!("it answered status pings for {} s", STEADY.as_secs()),
            Sign::Line => "it logged the line of `ready`; status pings it doesn't answer".to_owned(),
        };
        Some(format!(
            "this server logs no `Done (` line, and counts as up because {by}"
        ))
    }
}

/// What a server has shown of itself. Times are since its VM started.
#[derive(Debug, Default)]
pub struct Signs {
    /// The recipe's `ready = "log:…"`.
    line: Option<regex::Regex>,
    line_at: Option<Duration>,
    logged_at: Duration,
    done: Option<(Duration, f64)>,
    /// The first of the answers that no ping without one came after, and the last.
    answers: Option<(Duration, Duration)>,
}

impl Signs {
    pub fn new(line: Option<regex::Regex>) -> Signs {
        Signs {
            line,
            ..Signs::default()
        }
    }

    /// The server logged `text` (without its ANSI codes).
    pub fn logged(&mut self, text: &str, at: Duration) {
        self.logged_at = at;
        if self.done.is_none() {
            self.done = done_secs(text).map(|s| (at, s));
        }
        if self.line_at.is_none() && self.line.as_ref().is_some_and(|re| re.is_match(text)) {
            self.line_at = Some(at);
        }
    }

    /// Whether the server answered a ping.
    pub fn pinged(&mut self, answered: bool, at: Duration) {
        self.answers = answered.then(|| (self.answers.map_or(at, |(first, _)| first), at));
    }

    /// When it logged `Done (`, and the seconds it says there.
    pub fn done(&self) -> Option<(Duration, f64)> {
        self.done
    }

    /// Whether it is ready by a line of its log, not by a ping.
    pub fn has_line(&self) -> bool {
        self.line.is_some()
    }

    /// Whether it logged what the recipe waits for, if that is a line.
    pub fn is_line_there(&self) -> bool {
        self.line.is_none() || self.line_at.is_some()
    }

    /// Why the server counts as up at `now`, if it does.
    pub fn up(&self, now: Duration) -> Option<Sign> {
        let waited = |since: Duration, long| now.saturating_sub(since) >= long;
        let steady = |(first, last): (Duration, Duration)| last.saturating_sub(first) >= STEADY;
        if self.done.is_some() {
            Some(Sign::Done)
        } else if self.answers.is_some_and(steady) {
            Some(Sign::Answers)
        } else if self
            .line_at
            .is_some_and(|at| waited(self.logged_at, QUIET) || waited(at, AFTER_LINE))
        {
            Some(Sign::Line)
        } else {
            None
        }
    }

    /// What was missing until the time was up.
    pub fn missing(&self) -> String {
        match &self.line {
            Some(re) if self.line_at.is_none() => format!("no log line matching {:?}", re.as_str()),
            _ if self.done.is_some() => "no SLP answer on the direct address".to_owned(),
            Some(_) => "no `Done (` line and no steady answer to status pings".to_owned(),
            None => {
                "no `Done (` line and no steady answer to status pings. If this server says in other words \
                     that it is up, name them in propel.toml: ready = \"log:<regex>\" under [snapshot]"
                    .to_owned()
            }
        }
    }
}

/// Pings a server that starts, beside the wait for its `Done (` line, which it never holds up: a ping may
/// take a while in a server that isn't up yet. It ends by itself once this is dropped.
#[derive(Debug)]
pub struct Asker {
    heard: Arc<Mutex<Vec<Heard>>>,
}

/// When a ping ended, and what was answered.
type Heard = (Instant, Option<SlpResult>);

impl Asker {
    pub fn start(server: SocketAddr) -> Asker {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let theirs = Arc::downgrade(&heard);
        let ask = move || {
            loop {
                std::thread::sleep(ASK_EVERY);
                if theirs.strong_count() == 0 {
                    return;
                }
                let answer = slp::ping(server, ASK_TIMEOUT).ok();
                let Some(heard) = theirs.upgrade() else { return };
                heard
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((Instant::now(), answer));
            }
        };
        // Without it a server that logs `Done (` is ready all the same.
        let _ = std::thread::Builder::new().name("ready-ping".into()).spawn(ask);
        Asker { heard }
    }

    /// Of the pings since the last call.
    pub fn heard(&self) -> Vec<Heard> {
        std::mem::take(&mut *self.heard.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests;
