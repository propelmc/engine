//! The supervisor's object-store operations (spec §3.2): `snapshots push`, `snapshots pull` and
//! `snapshots prune --remote`. The store itself, its leases and its background pushes are
//! [`crate::daemon::remote::Remote`]'s.

use super::{Inner, Transfer, convert, guard};
use crate::daemon::remote::require;
use crate::remote::{ObjectStore, gc, pull};
use crate::snapshots;
use crate::{PropelError, Result};
use jiff::Timestamp;
use propel_proto::api::{InstanceState, PruneRequest, PullRequest, PushRequest, Snapshot};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// How long a push waits for its snapshot's disk tier to be written.
const DISK_WAIT: Duration = Duration::from_secs(30 * 60);

impl Inner {
    /// Live instances restoring from snapshot `id`.
    fn live_dependents(&self, id: &str) -> Vec<String> {
        self.listed()
            .into_iter()
            .filter(|l| l.live && l.record.as_ref().is_some_and(|r| r.instance.snapshot == id))
            .map(|l| l.id)
            .collect()
    }

    /// Waits for snapshot `id`'s disk tier (starting its job if none runs, a previous
    /// daemon's): a push uploads the chunks, never the hot file.
    fn await_disk_tier(&self, id: &str) -> Result<()> {
        let deadline = Instant::now() + DISK_WAIT;
        loop {
            self.refuse_if_shut()?;
            let m = snapshots::load(&self.cfg.store, id)?;
            if !snapshots::disk_pending(&m) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(PropelError::Internal(format!(
                    "{id}: its disk tier is still being written after {} s",
                    DISK_WAIT.as_secs()
                )));
            }
            self.disk.start(id);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub(super) fn push_snapshot(&self, arg: &str, req: PushRequest) -> Result<Snapshot> {
        self.refuse_if_shut()?;
        let _busy = Transfer::new(&self.transfers_in_flight);
        let r = require(self.cfg.remote.as_ref(), "`snapshots push`")?;
        let store = &self.cfg.store;
        let m = snapshots::find(store, arg, Some(&self.cfg.host), Timestamp::now())?;
        self.await_disk_tier(&m.id)?;
        let _l = store.lock_shared()?;
        // This push does what a background one would: one upload at a time.
        r.cancel_push(&m.id);
        let (m, report) = r.push(store, &m.id, &AtomicBool::new(false))?;
        if !report.already {
            crate::logln!(
                "propel-engine serve: {}: pushed to {} ({} objects, {} bytes, {:.0} ms)",
                m.id,
                report.key_prefix,
                report.uploaded.len(),
                report.bytes,
                report.ms
            );
        }
        if req.drop_local {
            let freed =
                snapshots::drop_local_memory(store, &m.id, &self.hot_env(), &|| self.live_dependents(&m.id))?;
            crate::logln!(
                "propel-engine serve: {}: local memory dropped ({freed} bytes); it restores from {}",
                m.id,
                r.cfg.store_id()
            );
            self.gate.released();
        }
        let now = snapshots::load(store, &m.id)?;
        Ok(convert::snapshot(store, &now, &self.cfg.host, Timestamp::now()))
    }

    pub(super) fn pull_snapshot(&self, req: PullRequest) -> Result<(Snapshot, bool)> {
        self.refuse_if_shut()?;
        let _busy = Transfer::new(&self.transfers_in_flight);
        let r = pull::PullRef::parse(&req.remote)?;
        let (os, src): (Arc<dyn ObjectStore>, pull::Source) = match &r {
            pull::PullRef::Url(url) => {
                let (_, mut src) = pull::public_source(url)?;
                src.trusted = req.trust_publisher;
                pull::check_trust(&src)?;
                (self.public_stores.at(&src.store)?, src)
            }
            _ => {
                let rm = require(self.cfg.remote.as_ref(), "`snapshots pull` of an id")?;
                (rm.os.clone(), pull::locate(&rm.cfg, &*rm.os, &r)?)
            }
        };
        let store = &self.cfg.store;
        let _l = store.lock_shared()?;
        let existed = snapshots::load(store, r.id()).is_ok();
        let (m, report) = pull::pull(store, &*os, &src, r.id(), req.chunks, &AtomicBool::new(false))?;
        if !report.already {
            crate::logln!(
                "propel-engine serve: {}: pulled from {}/{} ({} bytes, {:.0} ms){}",
                m.id,
                src.store,
                src.prefix,
                report.bytes,
                report.ms,
                if req.chunks { ", chunks included" } else { "" }
            );
        }
        Ok((
            convert::snapshot(store, &m, &self.cfg.host, Timestamp::now()),
            !existed,
        ))
    }

    /// What this host knows pins remote snapshots: volumes' committed snapshots, asleep
    /// instances' and live instances' snapshots. Refused while a volume can't be read or listed:
    /// its committed snapshot is unknown, and remote GC would take it for unpinned.
    fn known(&self) -> Result<gc::Known> {
        let mut k = gc::Known::default();
        let volumes = crate::volume::scan(&self.cfg.store);
        volumes.fail_closed("collect remote snapshots")?;
        for v in volumes.ok {
            if let Some(c) = &v.committed_snapshot {
                k.committed.insert(c.clone());
            }
            k.volumes.insert(v.id, v.committed_snapshot);
        }
        for r in guard(&self.table).sleeping.values() {
            if r.instance.state == InstanceState::Asleep {
                k.committed.insert(r.instance.snapshot.clone());
            }
        }
        for l in self.listed().into_iter().filter(|l| l.live) {
            if let Some(r) = &l.record {
                k.live.insert(r.instance.snapshot.clone());
            }
        }
        Ok(k)
    }

    pub(super) fn prune_remote(&self, req: &PruneRequest) -> Result<Value> {
        let r = require(self.cfg.remote.as_ref(), "`snapshots prune --remote`")?;
        let resp = gc::prune(&r.cfg, &*r.os, &self.known()?, Timestamp::now(), req.dry_run)?;
        for p in &resp.removed {
            crate::logln!(
                "propel-engine serve: remote GC: {} {} ({}, {} bytes)",
                if resp.dry_run { "would remove" } else { "removed" },
                p.key,
                p.reason,
                p.bytes
            );
        }
        serde_json::to_value(resp).map_err(PropelError::internal)
    }
}
