//! The daemon's object store (spec §3.2): its configuration, this host's leases (renewed on a
//! thread of their own) and background pushes.
//!
//! A background push (a hibernate's `push`, or `--remote-push-hibernate`) waits for its
//! snapshot's disk tier, then uploads it; a store that fails is retried with backoff
//! ([`RETRY_MIN`] → [`RETRY_MAX`]) until it answers or the job is cancelled (`snapshots rm`, a
//! prune, shutdown) — a cancel stops it inside an upload too. A push that can never succeed (the
//! store holds other objects under its keys) is dropped, not retried. Every push leases its
//! snapshot while it uploads, so remote GC elsewhere never takes an upload in progress for an
//! interrupted one. Meanwhile the local tiers stay authoritative, and the job keeps the daemon
//! up (`busy()`), as a pending disk tier does.
//!
//! Public snapshots are read from stores of their own ([`PublicStores`]).

use crate::remote::chunks::FetchPolicy;
use crate::remote::http::HttpStore;
use crate::remote::lease::{Leases, RENEW};
use crate::remote::{ObjectStore, RemoteConfig};
use crate::snapshots;
use crate::store::Store;
use crate::{PropelError, Result};
use propel_proto::ErrorCode;
use propel_proto::api::RemoteInfo;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

/// A failed background push's first retry delay, doubled per failure up to [`RETRY_MAX`].
pub const RETRY_MIN: Duration = Duration::from_secs(1);
pub const RETRY_MAX: Duration = Duration::from_secs(60);
/// How often a background push looks at a disk tier still being written.
const DISK_POLL: Duration = Duration::from_millis(200);

/// The daemon's object store and what it does with it.
pub struct Remote {
    pub cfg: RemoteConfig,
    pub os: Arc<dyn ObjectStore>,
    pub leases: Arc<Leases>,
    pub policy: FetchPolicy,
    /// Push every hibernate snapshot (`--remote-push-hibernate`), not only on request.
    pub push_on_hibernate: bool,
    pushes: Arc<PushJobs>,
    renewer: Mutex<Option<(Arc<Stop>, JoinHandle<()>)>>,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("cfg", &self.cfg)
            .field("push_on_hibernate", &self.push_on_hibernate)
            .finish_non_exhaustive()
    }
}

/// Where public snapshots are read from, by endpoint. All that read from one at a time share it, as each has
/// its own connections; it is gone with the last of them.
#[derive(Debug, Default)]
pub struct PublicStores(Mutex<BTreeMap<String, Weak<HttpStore>>>);

impl PublicStores {
    pub fn at(&self, endpoint: &str) -> Result<Arc<HttpStore>> {
        let mut stores = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        stores.retain(|_, s| s.strong_count() > 0);
        if let Some(s) = stores.get(endpoint).and_then(Weak::upgrade) {
            return Ok(s);
        }
        let cfg = RemoteConfig::public(endpoint)?;
        let s = Arc::new(HttpStore::new(cfg, FetchPolicy::default().timeout));
        stores.insert(endpoint.to_owned(), Arc::downgrade(&s));
        Ok(s)
    }
}

/// A stop flag a sleeping thread wakes for (and a push polls, `flag`).
#[derive(Debug, Default)]
pub(super) struct Stop {
    stopped: Mutex<bool>,
    cv: Condvar,
    pub(super) flag: AtomicBool,
}

impl Stop {
    pub(super) fn stop(&self) {
        self.flag.store(true, Ordering::SeqCst);
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.cv.notify_all();
    }

    pub(super) fn is_stopped(&self) -> bool {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sleeps `d` unless stopped first; whether it was stopped.
    pub(super) fn sleep(&self, d: Duration) -> bool {
        let g = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        let (g, _) = self
            .cv
            .wait_timeout_while(g, d, |s| !*s)
            .unwrap_or_else(PoisonError::into_inner);
        *g
    }
}

impl Remote {
    /// The store `cfg` names through `os`, leasing as `host`.
    pub fn new(
        store: &Store,
        cfg: RemoteConfig,
        os: Arc<dyn ObjectStore>,
        host: String,
        policy: FetchPolicy,
        push_on_hibernate: bool,
    ) -> Arc<Remote> {
        Remote::with_retry(store, cfg, os, host, policy, push_on_hibernate, RETRY_MIN)
    }

    /// [`Remote::new`] with a background push's first retry after `retry_min`.
    pub fn with_retry(
        store: &Store,
        cfg: RemoteConfig,
        os: Arc<dyn ObjectStore>,
        host: String,
        policy: FetchPolicy,
        push_on_hibernate: bool,
        retry_min: Duration,
    ) -> Arc<Remote> {
        let leases = Arc::new(Leases::new(cfg.clone(), os.clone(), host));
        let pushes = PushJobs::new(store.clone(), cfg.clone(), os.clone(), leases.clone(), retry_min);
        Arc::new(Remote {
            cfg,
            os,
            leases,
            policy,
            push_on_hibernate,
            pushes,
            renewer: Mutex::new(None),
        })
    }

    /// Renews the held leases every [`RENEW`] until [`Remote::shutdown`].
    pub fn start_renewer(&self) {
        self.start_renewer_every(RENEW);
    }

    fn start_renewer_every(&self, every: Duration) {
        let stop = Arc::new(Stop::default());
        let (leases, s) = (self.leases.clone(), stop.clone());
        let handle = std::thread::Builder::new()
            .name("lease-renew".into())
            .spawn(move || {
                while !s.sleep(every) {
                    leases.renew();
                }
            });
        match handle {
            Ok(h) => *self.renewer.lock().unwrap_or_else(PoisonError::into_inner) = Some((stop, h)),
            Err(e) => crate::logln!("propel-engine serve: warning: lease renewer not started: {e}"),
        }
    }

    pub fn info(&self) -> RemoteInfo {
        RemoteInfo {
            store: self.cfg.store_id(),
            prefix: self.cfg.prefix.clone(),
            signed: self.cfg.credentials.is_some(),
            host_id: self.leases.host().to_owned(),
            pushes_pending: self.pushes.pending(),
            leases: u32::try_from(self.leases.held().len()).unwrap_or(u32::MAX),
        }
    }

    /// Pushes snapshot `id` now (see [`crate::remote::push::push`]), leasing it meanwhile so no
    /// remote prune takes the upload for an interrupted one.
    pub fn push(
        &self,
        store: &Store,
        id: &str,
        cancel: &AtomicBool,
    ) -> Result<(crate::manifest::Manifest, crate::remote::push::PushReport)> {
        push_leased(store, &self.cfg, &*self.os, &self.leases, id, cancel)
    }

    /// Starts snapshot `id`'s background push (once per snapshot).
    pub fn push_later(&self, id: &str) {
        self.pushes.start(id);
    }

    /// The daemon's start with `--remote-push-hibernate`: the background pushes a previous
    /// daemon left unfinished (they live in memory only) start again — every one of `committed`
    /// (the volumes' hibernate snapshots) still here without a ready remote tier. Returns how
    /// many started.
    pub fn resume_pushes(&self, committed: impl IntoIterator<Item = String>) -> u32 {
        if !self.push_on_hibernate {
            return 0;
        }
        let mut n = 0;
        for id in committed {
            if snapshots::load(&self.pushes.store, &id)
                .is_ok_and(|m| crate::eligibility::remote_ready(&m).is_none())
            {
                self.push_later(&id);
                n += 1;
            }
        }
        n
    }

    /// Background pushes running or waiting to retry.
    pub fn pushes_pending(&self) -> u32 {
        self.pushes.pending()
    }

    /// Stops snapshot `id`'s background push and waits for it.
    /// Stops snapshot `id`'s background push and waits for it. Whether one was running.
    pub fn cancel_push(&self, id: &str) -> bool {
        self.pushes.cancel(id)
    }

    /// Stops every background push and waits for them.
    pub fn cancel_pushes(&self) -> Vec<String> {
        self.pushes.cancel_all()
    }

    /// The end of the daemon: the renewer stops, pushes are cancelled (their snapshots stay
    /// local; a later push or hibernate starts again), and the leases go — no instance here
    /// depends on them any more.
    pub fn shutdown(&self) {
        if let Some((stop, h)) = self.renewer.lock().unwrap_or_else(PoisonError::into_inner).take() {
            stop.stop();
            let _ = h.join();
        }
        self.pushes.cancel_all();
        self.leases.release_all();
    }
}

fn push_leased(
    store: &Store,
    cfg: &RemoteConfig,
    os: &dyn ObjectStore,
    leases: &Arc<Leases>,
    id: &str,
    cancel: &AtomicBool,
) -> Result<(crate::manifest::Manifest, crate::remote::push::PushReport)> {
    let _lease = leases.acquire(id)?;
    crate::remote::push::push(store, cfg, os, id, cancel)
}

#[derive(Debug)]
struct Job {
    generation: u64,
    stop: Arc<Stop>,
    handle: Option<JoinHandle<()>>,
}

/// The running background pushes.
struct PushJobs {
    store: Store,
    cfg: RemoteConfig,
    os: Arc<dyn ObjectStore>,
    leases: Arc<Leases>,
    jobs: Mutex<BTreeMap<String, Job>>,
    next: AtomicU64,
    retry_min: Duration,
}

impl PushJobs {
    fn new(
        store: Store,
        cfg: RemoteConfig,
        os: Arc<dyn ObjectStore>,
        leases: Arc<Leases>,
        retry_min: Duration,
    ) -> Arc<PushJobs> {
        Arc::new(PushJobs {
            store,
            cfg,
            os,
            leases,
            jobs: Mutex::new(BTreeMap::new()),
            next: AtomicU64::new(0),
            retry_min,
        })
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Job>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(self: &Arc<Self>, id: &str) {
        let mut g = self.lock();
        if g.contains_key(id) {
            return;
        }
        let generation = self.next.fetch_add(1, Ordering::SeqCst);
        let stop = Arc::new(Stop::default());
        let (me, owned, s) = (self.clone(), id.to_owned(), stop.clone());
        let handle = std::thread::Builder::new()
            .name(format!("push-{}", crate::store::op_suffix(id)))
            .spawn(move || me.run(&owned, &s, generation));
        match handle {
            Ok(h) => {
                g.insert(
                    id.to_owned(),
                    Job {
                        generation,
                        stop,
                        handle: Some(h),
                    },
                );
            }
            Err(e) => crate::logln!("propel-engine serve: {id}: push not started: {e}"),
        }
    }

    fn run(&self, id: &str, stop: &Stop, generation: u64) {
        let mut delay = self.retry_min;
        loop {
            if stop.is_stopped() {
                break;
            }
            match snapshots::load(&self.store, id) {
                Ok(m) if snapshots::disk_pending(&m) => {
                    if stop.sleep(DISK_POLL) {
                        break;
                    }
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    crate::logln!("propel-engine serve: {id}: push dropped: {e}");
                    break;
                }
            }
            let pushed = push_leased(&self.store, &self.cfg, &*self.os, &self.leases, id, &stop.flag);
            if stop.is_stopped() {
                break;
            }
            match pushed {
                Ok((_, r)) => {
                    crate::logln!(
                        "propel-engine serve: {id}: pushed to {} ({} bytes, {:.0} ms)",
                        r.key_prefix,
                        r.bytes,
                        r.ms
                    );
                    break;
                }
                Err(e) if e.code() == ErrorCode::RemoteStoreFailed => {
                    crate::logln!(
                        "propel-engine serve: {id}: push failed ({e}); the local tiers stay authoritative, retrying in {} ms",
                        delay.as_millis()
                    );
                    if stop.sleep(delay) {
                        break;
                    }
                    delay = (delay * 2).min(RETRY_MAX);
                }
                Err(e) => {
                    crate::logln!("propel-engine serve: {id}: push dropped: {e}");
                    break;
                }
            }
        }
        let mut g = self.lock();
        if g.get(id).is_some_and(|j| j.generation == generation) {
            g.remove(id);
        }
    }

    fn cancel(&self, id: &str) -> bool {
        let job = self.lock().remove(id);
        job.map(Self::stop).is_some()
    }

    fn cancel_all(&self) -> Vec<String> {
        let jobs = std::mem::take(&mut *self.lock());
        let ids = jobs.keys().cloned().collect();
        for (_, j) in jobs {
            Self::stop(j);
        }
        ids
    }

    fn stop(mut j: Job) {
        j.stop.stop();
        if let Some(h) = j.handle.take() {
            let _ = h.join();
        }
    }

    fn pending(&self) -> u32 {
        u32::try_from(self.lock().len()).unwrap_or(u32::MAX)
    }
}

/// `invalid_argument` for an operation that needs a store when the daemon has none.
pub fn no_store(what: &str) -> PropelError {
    PropelError::InvalidArgument(format!(
        "{what} needs an object store: start the daemon with `propel-engine serve --remote-url URL` (or PROPEL_REMOTE_URL)"
    ))
}

/// The daemon's store, or [`no_store`].
pub fn require<'a>(r: Option<&'a Arc<Remote>>, what: &str) -> Result<&'a Arc<Remote>> {
    r.ok_or_else(|| no_store(what))
}

#[cfg(test)]
mod tests;
