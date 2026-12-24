//! What a command does about a daemon that answered but isn't as it should be: of another build,
//! after an upgrade. The Mac's own daemon ([`crate::mac`]) and the one in WSL2 ([`crate::wsl`]) are
//! treated alike: an idle one is replaced, a busy one is `version_mismatch` except for what drains it.
//! Whether it is busy is its own answer (`Health.busy`, [`Health::is_busy`]), the same one that keeps
//! it from idling out.

use crate::client::Client;
use propel_proto::api::{Health, Instance};

/// Whether a daemon of another build may be replaced under a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Replace an idle daemon; refuse a busy one (`version_mismatch`).
    Strict,
    /// Replace an idle daemon; talk to a busy one anyway (with a warning), so its instances can
    /// be listed and killed.
    Lenient,
}

/// What a command does about a daemon that answered ([`verdict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It is as it should be.
    Current,
    /// It isn't, and nothing is lost if it goes.
    Replace,
    /// It isn't and stays, but the command only reads or ends what it runs.
    Drain,
    Refuse,
}

/// The verdict on the daemon that answered `h`: `current` if it is as it should be, and `replaceable` if
/// this build has one to take its place.
pub fn verdict(h: &Health, current: bool, replaceable: bool, policy: Policy) -> Verdict {
    if current {
        Verdict::Current
    } else if !h.is_busy() && replaceable {
        Verdict::Replace
    } else if policy == Policy::Lenient && h.api == propel_proto::API_VERSION {
        Verdict::Drain
    } else {
        Verdict::Refuse
    }
}

/// What the daemon whose health is `h` is busy with (`None` when it isn't): how many instances and
/// builds, how many disk tiers it is still writing (ended now, it loses the hot tier they are written
/// from, and with it the snapshot) and pushes it still has pending. Its instance ids are asked of `c`.
pub fn busy_of(h: &Health, c: &Client) -> Option<String> {
    let disk = h.disk_tiers_pending.unwrap_or(0);
    let pushes = h.pushes_pending();
    if !h.is_busy() {
        return None;
    }
    // Busy with nothing counted: what holds it up has no count in health.
    let uncounted = h.instances == 0 && h.prepares_in_flight == 0 && h.background_jobs() == 0;
    let ids = c
        .get::<Vec<Instance>>("/v1/instances")
        .map(|v| v.into_iter().map(|i| i.id).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    Some(format!(
        "{} instance(s) and {} build(s){}{}{}",
        h.instances,
        h.prepares_in_flight,
        if disk > 0 {
            format!(", writing {disk} disk tier(s)")
        } else {
            String::new()
        },
        if pushes > 0 {
            format!(", pushing {pushes} snapshot(s)")
        } else if uncounted {
            ", and holds a network group, a wake or a push or pull in flight".to_owned()
        } else {
            String::new()
        },
        if ids.is_empty() {
            String::new()
        } else {
            format!(" ({ids})")
        }
    ))
}

#[cfg(test)]
mod tests;
