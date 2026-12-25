//! Remote pins (spec §3.2): `leases/<snapshot_id>/<host_id>` `{"expires_at": …}`, written while
//! any instance on this host pages from (or was restored from) a remote snapshot, renewed every
//! [`RENEW`], good for [`TTL`], and deleted when the last such instance ends. Remote GC keeps a
//! snapshot with any lease that hasn't been expired for [`SKEW`] by GC's clock (the writer's
//! clock set `expires_at`), so a host that dies keeps it pinned for at most `TTL + SKEW`.

use super::{ObjectStore, RemoteConfig, StoreError, lease_key, lease_prefix, put_bytes};
use crate::{PropelError, Result};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How long a lease pins its snapshot past its last renewal.
pub const TTL: Duration = Duration::from_secs(300);
/// How often a held lease is renewed.
pub const RENEW: Duration = Duration::from_secs(60);
/// How far apart two hosts' clocks may be: a lease pins until this long past its `expires_at`
/// on the reader's clock, so a writer whose clock runs behind never sees its fresh lease
/// collected.
pub const SKEW: Duration = Duration::from_secs(300);

/// A lease object's body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseBody {
    pub expires_at: Timestamp,
    /// The snapshot and host it pins for (informational: the key says the same).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl LeaseBody {
    pub fn new(snapshot: &str, host: &str, now: Timestamp) -> LeaseBody {
        LeaseBody {
            expires_at: now + SignedDuration::try_from(TTL).expect("a small duration"),
            snapshot: Some(snapshot.to_owned()),
            host: Some(host.to_owned()),
        }
    }

    /// Whether a lease object's raw body still pins at `now` (the reader's clock): until
    /// [`SKEW`] past its `expires_at`. One that doesn't parse pins (GC never deletes on a
    /// guess); it is only ever this host's own write or an operator's.
    pub fn pins(raw: &[u8], now: Timestamp) -> bool {
        let skew = SignedDuration::try_from(SKEW).expect("a small duration");
        serde_json::from_slice::<LeaseBody>(raw).map_or(true, |b| {
            b.expires_at.checked_add(skew).map_or(true, |until| until > now)
        })
    }
}

/// Writes (or renews) this host's lease on `snapshot`.
pub fn put(
    cfg: &RemoteConfig,
    os: &dyn ObjectStore,
    snapshot: &str,
    host: &str,
    now: Timestamp,
) -> std::result::Result<(), StoreError> {
    let body = serde_json::to_vec(&LeaseBody::new(snapshot, host, now)).expect("a lease always serialises");
    put_bytes(os, &lease_key(cfg, snapshot, host), &body)
}

/// The hosts holding a lease on `snapshot` and whether each still pins at `now`.
pub fn read(
    cfg: &RemoteConfig,
    os: &dyn ObjectStore,
    snapshot: &str,
    now: Timestamp,
) -> std::result::Result<Vec<(String, bool)>, StoreError> {
    let prefix = lease_prefix(cfg, snapshot);
    let mut out = Vec::new();
    for o in os.list(&prefix)? {
        let Some(host) = o.key.strip_prefix(&prefix) else {
            continue;
        };
        let pins = match os.get(&o.key) {
            Ok(raw) => LeaseBody::pins(&raw, now),
            // Deleted since the listing: it no longer pins.
            Err(StoreError::NotFound(_)) => false,
            Err(e) => return Err(e),
        };
        out.push((host.to_owned(), pins));
    }
    Ok(out)
}

/// This host's leases, refcounted per snapshot: the first holder writes the lease, the last
/// release deletes it, [`Leases::renew`] rewrites every held one.
///
/// `held` is only locked to count, never while the store is asked: a store that hangs holds up
/// the servers of that one snapshot, but no other's, nor the health check ([`Leases::held`]).
pub struct Leases {
    cfg: RemoteConfig,
    os: Arc<dyn ObjectStore>,
    host: String,
    held: Mutex<BTreeMap<String, Held>>,
}

#[derive(Debug, Default)]
struct Held {
    /// 0 while the last holder's release, or [`Leases::release_all`], deletes the lease.
    holders: u32,
    /// Whether we wrote the lease and haven't tried to delete it since. Locked while it is written
    /// or deleted, so that the two never overtake each other. Taken before `Leases::held`, never
    /// the other way round.
    stored: Arc<Mutex<bool>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl std::fmt::Debug for Leases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Leases")
            .field("host", &self.host)
            .field("held", &*self.guard())
            .finish_non_exhaustive()
    }
}

impl Leases {
    pub fn new(cfg: RemoteConfig, os: Arc<dyn ObjectStore>, host: String) -> Leases {
        Leases {
            cfg,
            os,
            host,
            held: Mutex::new(BTreeMap::new()),
        }
    }

    fn guard(&self) -> MutexGuard<'_, BTreeMap<String, Held>> {
        lock(&self.held)
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// Snapshots leased now.
    pub fn held(&self) -> Vec<String> {
        let held = self.guard();
        held.iter()
            .filter(|(_, h)| h.holders > 0)
            .map(|(s, _)| s.clone())
            .collect()
    }

    /// One more holder of `snapshot`'s lease; the first writes it, and its failure is the
    /// caller's (`remote_store_failed`: an instance that can't pin what it pages from doesn't
    /// start). The returned guard releases it.
    pub fn acquire(self: &Arc<Self>, snapshot: &str) -> Result<LeaseGuard> {
        let stored = {
            let mut held = self.guard();
            let h = held.entry(snapshot.to_owned()).or_default();
            h.holders += 1;
            h.stored.clone()
        };
        // If the PUT fails, `in_store` is unlocked first, then `guard` drops and takes the holder
        // back.
        let guard = LeaseGuard {
            leases: self.clone(),
            snapshot: snapshot.to_owned(),
        };
        let mut in_store = lock(&stored);
        // `release_all` came while we waited: the lease would be nobody's to delete.
        if !self
            .guard()
            .get(snapshot)
            .is_some_and(|h| h.holders > 0 && Arc::ptr_eq(&h.stored, &stored))
        {
            return Err(PropelError::DaemonUnreachable {
                host: "this daemon".into(),
                message: "it is shutting down".into(),
            });
        }
        if !*in_store {
            put(&self.cfg, &*self.os, snapshot, &self.host, Timestamp::now())
                .map_err(|e| e.store_failed(&format!("leasing {snapshot}")))?;
            *in_store = true;
        }
        drop(in_store);
        Ok(guard)
    }

    fn release(&self, snapshot: &str) {
        let stored = {
            let mut held = self.guard();
            // After `release_all` there is no entry, or nobody is counted in it.
            let Some(h) = held.get_mut(snapshot).filter(|h| h.holders > 0) else {
                return;
            };
            h.holders -= 1;
            if h.holders > 0 {
                return;
            }
            h.stored.clone()
        };
        self.delete_unheld(snapshot, &stored);
    }

    /// Deletes the lease on `snapshot`, unless somebody holds it again by the time it's our turn.
    fn delete_unheld(&self, snapshot: &str, stored: &Arc<Mutex<bool>>) {
        let mut in_store = lock(stored);
        // An entry with another `stored` is a later one, and its own holders' business.
        let unheld = |held: &BTreeMap<String, Held>| {
            held.get(snapshot)
                .is_some_and(|h| h.holders == 0 && Arc::ptr_eq(&h.stored, stored))
        };
        if !unheld(&self.guard()) {
            return;
        }
        if std::mem::take(&mut *in_store)
            && let Err(e) = self.os.delete(&lease_key(&self.cfg, snapshot, &self.host))
        {
            // It lapses within TTL anyway.
            crate::logln!("propel-engine serve: warning: removing the lease on {snapshot}: {e}");
        }
        // Whoever came meanwhile waits for `stored`, and then writes the lease again.
        let mut held = self.guard();
        if unheld(&held) {
            held.remove(snapshot);
        }
    }

    /// Rewrites every held lease (the renewer calls it every [`RENEW`]). Failures are logged:
    /// a lease that can't be renewed lapses after [`TTL`], which is all GC needs to know.
    ///
    /// Each is rewritten under its lock, and only while it's in the store: a release in between
    /// deletes it after this PUT, never before it (which would leave a lease nobody holds pinning
    /// the snapshot for a whole TTL).
    pub fn renew(&self) -> usize {
        let mut ok = 0;
        for s in self.held() {
            let Some(stored) = self.guard().get(&s).map(|h| h.stored.clone()) else {
                continue;
            };
            let in_store = lock(&stored);
            if !*in_store {
                continue;
            }
            match put(&self.cfg, &*self.os, &s, &self.host, Timestamp::now()) {
                Ok(()) => ok += 1,
                Err(e) => crate::logln!("propel-engine serve: warning: renewing the lease on {s}: {e}"),
            }
        }
        ok
    }

    /// Deletes every held lease (a clean shutdown: nothing here depends on them any more).
    pub fn release_all(&self) {
        let all: Vec<_> = {
            let mut held = self.guard();
            held.iter_mut()
                .map(|(s, h)| {
                    h.holders = 0;
                    (s.clone(), h.stored.clone())
                })
                .collect()
        };
        for (s, stored) in all {
            self.delete_unheld(&s, &stored);
        }
    }
}

/// One holder of a lease; dropping it releases it.
#[derive(Debug)]
pub struct LeaseGuard {
    leases: Arc<Leases>,
    snapshot: String,
}

impl LeaseGuard {
    pub fn snapshot(&self) -> &str {
        &self.snapshot
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.leases.release(&self.snapshot);
    }
}

#[cfg(test)]
mod tests;
