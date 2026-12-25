//! `POST /v1/instances/{id}/checkpoint` ([`crate::checkpoint`] has the rules).
//!
//! The request's thread admits a memory plan ([`rules::admit`], on [`Host`]) under a [`super::Turn`]
//! ahead of the queue, and its successor under one of its own room, so what the old VM frees goes to its
//! successor alone: a fresh hot file, or the parent's taken over, and where the dump goes ([`Staged`],
//! made before anyone is drained: beside the hot tier or, short of RAM on Linux, on the store's disk),
//! allocated. It runs the guest's `prep` (GC) only when asked — before any player is drained, never
//! while they wait, and a server too busy for it is refused (`vm::settle`) — reserves the slot, drains
//! it ([`super::handoff`]) and hands a [`Job`] to the instance's own thread, which owns the VM: it holds
//! new connections, waits until the server lists nobody, pauses, snapshots and kills it, and reports the
//! files. The request's thread then fills the hot tier ([`Inner::fill_hot`]), commits the manifest,
//! restores the successor into the reserved slot (taking over the hand-off) and starts the forks; the
//! disk tier is compressed only after them, so it never slows their restores.
//!
//! The request's timeout bounds each wait of its own (its turn, the drain, the successor, the
//! forks), not their sum: a dump through the store's disk takes as long as the disk does
//! ([`crate::vmm::snapshot_timeout`]), and the successor gets all of its time after it.
//!
//! Failure cleanup: refused before the pause, the VM is `ready` again and its gate live (held
//! reconnects spliced back into it), unless its server crashed, and then that is the answer
//! ([`Slot::over`]); after it, the dropped [`super::handoff::Handoff`] and
//! [`super::Reserved`] idle the gate (no client hangs), and the staging files and an uncommitted
//! hot file are removed by their guards — but a parent's hot file it took over, which goes back
//! to the parent as long as nothing was written to it ([`HotGuard`]). The instance's VM maps
//! that file until it is killed, so it is written only after its thread reported the dump: by
//! then the VM is reaped.

use super::plugins::{ClaimedServer, ServerUse};
use super::{EvictingHot, Inner, Knobs, Order, guard, not_running, send_transfers};
use crate::boot::{stop_checkpoint, stop_requested, with_cancel};
use crate::checkpoint::{self as rules, Captured, NewHot, PlanCtx, PlanHost};
use crate::fsx::RemoveOnDrop;
use crate::instance::host::{Live as Vm, Placeholder, check_room};
use crate::instance::{self, Claim, Listed, SpawnSpec};
use crate::manifest::HotKind;
use crate::room::{self, Loads};
use crate::snapshots::hot::{Dump, HotEnv, HotFile, Refilled};
use crate::snapshots::{self, Rehomed};
use crate::staging::{self, Staged};
use crate::vm::{SnapshotFiles, StagingDir};
use crate::vsock::Control;
use crate::{PropelError, Result};
use propel_proto::api::{CheckpointRequest, CheckpointResponse, CheckpointTimings};
use propel_proto::control::{HealthResult, Op, PREP_TIMEOUT};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the server gets to list nobody once its players were drained.
const PLAYERS_GONE: Duration = Duration::from_secs(5);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the request waits for its instance's thread to take it, beyond what a snapshot may take.
const REPORT_MARGIN: Duration = Duration::from_secs(60);

/// A checkpoint handed to an instance's thread.
#[derive(Debug)]
pub(super) struct Job {
    staging: StagingDir,
    /// A hot file the VM maps that the dump will be refilled into: which of its pages the VM
    /// had of its own is read once they are dumped ([`crate::snapshots::hot::own_pages_of`]).
    own_of: Option<PathBuf>,
    /// How long new connections are held at most.
    hold_until: Instant,
    done: mpsc::Sender<std::result::Result<Capture, PropelError>>,
}

impl Job {
    /// Answers the request waiting for it; `false` when it gave up waiting (gone).
    pub(super) fn finish(self, r: std::result::Result<Capture, PropelError>) -> bool {
        self.done.send(r).is_ok()
    }
}

/// What the instance's thread captured.
#[derive(Debug)]
pub(super) struct Capture {
    files: SnapshotFiles,
    /// The pages of [`Job::own_of`] the VM had of its own (`None`: not asked, or unknown).
    own: Option<Vec<bool>>,
    log_offset: Option<u64>,
    uptime_ms: Option<u64>,
    snapshot_ms: f64,
}

/// An instance's checkpoint slot: the job its thread takes as soon as it is offered. Its thread
/// closes it when it ends, so a job offered too late is refused at once (never left waiting
/// for a thread that will not take it). If its server crashed it does so before the VM goes, and says why:
/// a request that is waiting for the guest then finds the reason here ([`Slot::over`]).
#[derive(Debug, Clone, Default)]
pub(super) struct Slot(Arc<Mutex<SlotState>>);

#[derive(Debug, Default)]
struct SlotState {
    job: Option<Job>,
    closed: bool,
    /// What its server crashed of, if it did.
    crash: Option<PropelError>,
}

impl Slot {
    /// Hands `job` to the instance's thread; `Err` gives it back when that thread has ended.
    pub(super) fn offer(&self, job: Job) -> std::result::Result<(), Job> {
        let mut g = guard(&self.0);
        if g.closed {
            return Err(job);
        }
        g.job = Some(job);
        drop(g);
        crate::bell::ring();
        Ok(())
    }

    /// The thread's side: whether a job waits for it.
    pub(super) fn offered(&self) -> bool {
        guard(&self.0).job.is_some()
    }

    /// The waiting job, if any (the thread's side, or a request that gave up).
    pub(super) fn take(&self) -> Option<Job> {
        guard(&self.0).job.take()
    }

    /// What the thread reports for the job that `rx` belongs to, if it takes it `within` that time. From then on
    /// giving up would lose the server for nothing, and all that is waited for has an end of its own: the guest,
    /// the dump, and for what the guest never had a store that gives nothing more.
    fn report(
        &self,
        rx: &mpsc::Receiver<std::result::Result<Capture, PropelError>>,
        within: Duration,
    ) -> std::result::Result<std::result::Result<Capture, PropelError>, mpsc::RecvTimeoutError> {
        match rx.recv_timeout(within) {
            Err(mpsc::RecvTimeoutError::Timeout) if self.take().is_none() => {
                rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            }
            r => r,
        }
    }

    /// What a checkpoint of `l` is told once no job is taken any more: what its server crashed of, or that
    /// it doesn't run.
    pub(super) fn over(&self, l: &Listed) -> Option<PropelError> {
        let g = guard(&self.0);
        g.closed
            .then(|| g.crash.clone().unwrap_or_else(|| not_running(l)))
    }

    /// The thread ends, or its server crashed (`crash`): a waiting job is dropped (its request sees its
    /// sender go) and later offers are refused.
    pub(super) fn close(&self, crash: Option<PropelError>) {
        let mut g = guard(&self.0);
        g.closed = true;
        g.crash = g.crash.take().or(crash);
        g.job = None;
    }
}

/// What becomes of the new snapshot's hot file if the checkpoint ends before its commit: removed,
/// its pages handed back — but the parent's, taken over ([`snapshots::rehome_take`]), goes back to it
/// ([`snapshots::rehome_give_back`]) until the first write into it.
struct HotGuard<'a> {
    /// The file, until the manifest names it ([`HotGuard::disarm`]).
    path: Option<&'a Path>,
    /// Whose it was.
    parent: Option<Rehomed>,
    /// Set by [`snapshots::hot::refill`] before it first writes a handed-over file.
    touched: AtomicBool,
    kind: &'a HotKind,
    store: &'a crate::store::Store,
    env: &'a dyn HotEnv,
}

impl HotGuard<'_> {
    /// The manifest names the file now: it stays.
    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for HotGuard<'_> {
    fn drop(&mut self) {
        let Some(path) = self.path else { return };
        match self.parent.take() {
            Some(r) if !self.touched.load(Ordering::SeqCst) => {
                let back = snapshots::rehome_give_back(self.store, &r, self.env, crate::boot::stop_requested);
                crate::logln!(
                    "propel-engine serve: the checkpoint didn't use the hot tier of {}: {}",
                    r.parent,
                    match back {
                        snapshots::GaveBack::Returned => "it went back to it",
                        snapshots::GaveBack::Removed => "removed (it was re-warmed meanwhile)",
                    }
                );
            }
            _ => {
                snapshots::remove_hot_file(self.store, path, self.kind, self.env);
            }
        }
    }
}

/// The daemon as a checkpoint's memory plans are admitted on it ([`rules::admit`]).
struct Host<'a> {
    inner: &'a Inner,
    /// The admission's turn: let go only while a disk tier is finished.
    turn: Option<super::Turn>,
    deadline: Instant,
    /// The checkpoint's op and its instance.
    op: &'a str,
    id: &'a str,
    /// The last refusal over 2 MiB pages that couldn't be made though the memory is there.
    in_pieces: Option<PropelError>,
}

impl Host<'_> {
    /// `r`, its refusal kept in [`Host::in_pieces`] if it is one of those.
    fn noting<T>(&mut self, r: Result<T>) -> Result<T> {
        r.inspect_err(|e| {
            if crate::hugepool::in_pieces(e).is_some() {
                self.in_pieces = Some(e.clone());
            }
        })
    }

    /// What `last` refused, once every plan was.
    fn refusal(&mut self, last: PropelError) -> PropelError {
        refusal(last, self.in_pieces.take())
    }
}

/// Why a checkpoint of whose plans the last was refused by `last` got none: the last one may have been short of
/// something else than 2 MiB pages, which another had the memory for, but `in_pieces`. In small ones it may fit.
fn refusal(last: PropelError, in_pieces: Option<PropelError>) -> PropelError {
    match in_pieces {
        Some(e) if last.code() == propel_proto::ErrorCode::CapacityExhausted => e,
        _ => last,
    }
}

impl PlanHost for Host<'_> {
    type Room = Placeholder;
    /// A hugetlbfs file, made; a tmpfs one is the dump, renamed later.
    type Fresh = Option<HotFile>;
    type Dump = Staged;

    fn store(&self) -> &crate::store::Store {
        &self.inner.cfg.store
    }
    fn hold(&mut self, pages: u64, ram: u64, holds: &[Claim]) -> Result<Vec<Placeholder>> {
        let what = instance::RamUse::CheckpointStaging;
        self.noting(check_room(self.inner.run(), pages, ram, what, holds))
    }
    fn evict(&mut self, except: &[&str], short: &PropelError) -> bool {
        self.inner.evict_idle_hot(except, short)
    }
    fn fresh_hot(&mut self, c: &PlanCtx<'_>) -> Result<Option<HotFile>> {
        let env = self.inner.hot_env();
        if *c.kind == HotKind::Hugetlbfs {
            self.noting(env.create(c.kind, c.hot_path, c.mem, &mut None).map(Some))
        } else {
            env.check(c.kind).map(|()| None)
        }
    }
    fn dump_on_disk(&mut self, bytes: u64) -> Result<Staged> {
        self.inner
            .with_space_of_bases(|| Staged::on_disk(self.store(), self.op, bytes))
    }
    fn finish_disk_tier(&mut self, id: &str) -> Result<()> {
        // It takes seconds: others are admitted meanwhile.
        self.turn = None;
        crate::logln!(
            "propel-engine serve: checkpoint {}: short of room: finishing the disk tier of {id} to hand its hot tier over",
            self.id
        );
        if !self.inner.disk.rush(&[id.to_owned()], super::RUSH_WAIT) {
            crate::logln!(
                "propel-engine serve: the disk tier took longer than {:?}",
                super::RUSH_WAIT
            );
        }
        self.turn = Some(self.inner.gate.turn(Some(self.deadline), Order::First)?);
        Ok(())
    }
}

fn ms(t: Instant) -> f64 {
    crate::boot::ms(t.elapsed())
}

/// Starts a committed snapshot's disk tier when dropped: on the checkpoint's success, after the
/// successor and the forks; on any failure after the commit, at once.
struct DiskAfter {
    disk: Option<Arc<super::super::disk::DiskJobs>>,
    id: String,
}

impl Drop for DiskAfter {
    fn drop(&mut self) {
        if let Some(d) = &self.disk {
            d.start(&self.id);
        }
    }
}

impl Inner {
    /// The instance thread's side: the job run on its VM. An error with the VM handed back left
    /// it `ready` (its clients let in again), or its memory is lost ([`Vm::memory_failure`]), and its own
    /// loop ends it; one without came after the pause.
    pub(super) fn capture(
        &self,
        live: Vm,
        job: &Job,
        mem_mib: u32,
    ) -> std::result::Result<Capture, (Option<Box<Vm>>, PropelError)> {
        let id = live.record().instance.id.clone();
        // New connections wait from here (a drained gate is handed off already).
        live.hold_clients(job.hold_until);
        // Up to the pause all of this waits for the guest, in vain once its memory is lost.
        let ready = with_cancel(live.lost(), || {
            // No player's session is in the snapshot: the server saw them all leave.
            let s = live.status_when(PLAYERS_GONE, rules::nobody_online)?;
            if !rules::nobody_online(&s) {
                return Err(PropelError::InUse {
                    kind: "instance".into(),
                    id: id.clone(),
                    dependents: vec![format!(
                        "the server still lists players {} s after they were drained",
                        PLAYERS_GONE.as_secs()
                    )],
                });
            }
            // No `prep` here: a full dump writes every byte whatever the GC freed, so it would only
            // lengthen the blink (`prep: true` runs it before the drain instead).
            let (mut c, _) = Control::connect_unless(&live.vsock(), CONTROL_TIMEOUT, &stop_requested)?;
            // Where a restored instance's log starts, and the guest's clock at the snapshot point.
            let log_offset = crate::vm::log_end(&mut c, CONTROL_TIMEOUT);
            let health = c.call_unless::<HealthResult>(Op::Health, CONTROL_TIMEOUT, Some(&stop_requested));
            stop_checkpoint("before the checkpoint's pause")?;
            Ok((log_offset, health.ok().map(|h| h.uptime_ms)))
        });
        let (log_offset, uptime_ms) = match ready {
            Ok(r) => r,
            Err(e) => {
                live.open_clients();
                let e = live.memory_failure().unwrap_or(e);
                return Err((Some(Box::new(live)), e));
            }
        };
        // Pause, snapshot, kill: the VM is gone either way from here, never resumed.
        let t = Instant::now();
        let pid = live.pid();
        let paused = live.into_vm(mem_mib).pause().map_err(|e| (None, e))?;
        // Read once the dump is complete, never before: `snapshot/create` itself writes guest
        // memory after the pause (the vsock's reset event), and a page read as the file's until
        // then would be skipped with that write in it.
        let mut own = None;
        let (files, _) = paused
            .snapshot_and_kill(&job.staging, &mut || {
                own = job
                    .own_of
                    .as_deref()
                    .and_then(|hot| crate::snapshots::hot::own_pages_of(pid, hot));
            })
            .map_err(|e| (None, e))?;
        Ok(Capture {
            files,
            own,
            log_offset,
            uptime_ms,
            snapshot_ms: ms(t),
        })
    }

    /// The dump's file beside the hot tiers, its room `room` held already: allocated now, the dump
    /// only copies (~0.2 s for 2 GiB into 2 MiB tmpfs pages rather than ~0.8 s into fresh 4 KiB ones).
    /// Returns what must stay held until the hot tier is filled.
    fn stage_beside_hot(
        &self,
        kind: &HotKind,
        op: &str,
        mem: u64,
        room: Option<Placeholder>,
    ) -> Result<(Staged, Option<Placeholder>)> {
        let env = EvictingHot(self);
        let dir = self.cfg.store.mem_staging(kind, op);
        let staged = Staged::allocated_beside_hot(kind, dir, room, |to| {
            Ok(self.cfg.gvisor.is_none() && env.stage(to, mem)?)
        })?;
        env.prepare(staged.0.dir());
        Ok(staged)
    }

    /// The captured memory into the new snapshot's hot tier at `path`: copied into a fresh file
    /// (`file`; a tmpfs dump is renamed), or written into the parent's where it differs (its VM is
    /// gone: nothing maps it now).
    fn fill_hot(
        &self,
        file: Option<HotFile>,
        guard: &HotGuard<'_>,
        path: &Path,
        dump: Dump<'_>,
        own: Option<&[bool]>,
        parent: &crate::manifest::Manifest,
    ) -> Result<Refilled> {
        let fresh = |(bytes, nonzero_bytes)| Refilled {
            bytes,
            nonzero_bytes,
            changed_bytes: nonzero_bytes,
        };
        let mem = &parent.artifacts.mem;
        match file {
            Some(f) => {
                let filled = snapshots::hot::fill(f, dump)?;
                guard
                    .env
                    .settle(guard.kind, path, &snapshots::hot::id_of(path), true);
                Ok(fresh(filled))
            }
            None if guard.parent.is_some() => snapshots::hot::refill(
                HotFile::open_existing(guard.kind, path, mem.bytes)?,
                dump,
                own,
                mem.nonzero_bytes,
                &guard.touched,
            ),
            None => snapshots::hot::install(guard.env, guard.kind, dump, path)
                .map(|h| fresh((h.bytes, h.nonzero_bytes))),
        }
    }

    /// `POST /v1/instances/{id}/checkpoint`.
    #[allow(clippy::too_many_lines)]
    pub(super) fn checkpoint(
        self: &Arc<Self>,
        arg: &str,
        req: CheckpointRequest,
    ) -> Result<CheckpointResponse> {
        let t0 = Instant::now();
        let started = instance::mono_ns();
        self.refuse_if_shut()?;
        rules::check_request(&req)?;
        let l = self.find_live(arg)?;
        let r = l.record.clone().ok_or_else(|| not_running(&l))?;
        if let Some(v) = &r.instance.volume {
            return Err(rules::volume_refused(
                &l.id,
                r.instance.volume_name.as_deref().unwrap_or(v),
            ));
        }
        if r.instance.state != propel_proto::api::InstanceState::Ready {
            return Err(not_running(&l));
        }
        let slot = r
            .instance
            .slot
            .and_then(|s| u16::try_from(s).ok())
            .ok_or_else(|| not_running(&l))?;
        let job_slot = guard(&self.table)
            .live
            .get(&l.id)
            .and_then(|x| x.ckpt.clone())
            .ok_or_else(|| not_running(&l))?;
        // No server that is loading plugins, or that some failed in, becomes a snapshot.
        let _server = ClaimedServer::new(&self.table, &l, ServerUse::Checkpoint)?;
        let carry_on = req.restore_successor;
        let store = &self.cfg.store;
        let env = self.hot_env();
        let mut timings = CheckpointTimings::default();
        self.yield_prewarm(None);

        // The store, shared, until the snapshot is committed and restored from: no `rm` or
        // `prune` sees it half-made or removes it under its successor. Waited for before the
        // budget starts: the drain and the successor's turn get all of it.
        let _store = store.lock_shared()?;
        let within = || Instant::now() + Duration::from_millis(req.timeout_ms.max(1));
        let parent = crate::snapshots::load(store, &r.instance.snapshot)?;
        let id = crate::store::snapshot_id();
        let op = crate::store::op_id();
        let mem_bytes = parent.artifacts.mem.bytes;
        let mem_mib = u32::try_from(mem_bytes >> 20).unwrap_or(u32::MAX);

        // 1. Admit, before anyone is touched: the hot tier (a hugetlbfs file is created now,
        // its pages taken), the staging copy, the forks and their slots, under a turn ahead of the queue.
        // The turn is let go once they are admitted: the guest-paced drain, capture and the hot
        // tier's fill never hold every other tenant's spawn, reset or snap behind it.
        let deadline = within();
        let turn = self.gate.turn(Some(deadline), Order::First)?;
        let t = Instant::now();
        // An auto name is claimed until the commit: two checkpoints of one parent never pick
        // the same one.
        let (name, _name_claim) = match &req.name {
            Some(n) => (n.clone(), None),
            None => {
                let all = crate::snapshots::list(store)?;
                let mut claimed = guard(&self.snap_names);
                let names: Vec<String> = all
                    .into_iter()
                    .filter_map(|e| e.ok().and_then(|m| m.name))
                    .chain(claimed.iter().cloned())
                    .collect();
                let n = rules::auto_name(parent.name.as_deref(), names.iter().map(String::as_str));
                claimed.insert(n.clone());
                drop(claimed);
                let claim = super::Claim {
                    set: &self.snap_names,
                    names: vec![n.clone()],
                };
                (n, Some(claim))
            }
        };
        // Slots first (the cheapest refusal), then a memory plan.
        let free = self.pool.free();
        if (req.spawn as usize) > free {
            return Err(PropelError::CapacityExhausted {
                unit: "slots".into(),
                resource: format!(
                    "instances: {} fork(s) asked for, {free} slot(s) free (propel-engine serve --max-instances)",
                    req.spawn
                ),
                need: u64::from(req.spawn),
                available: free as u64,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            });
        }
        let mut host = Host {
            inner: self,
            turn: Some(turn),
            deadline,
            op: &op,
            id: &l.id,
            in_pieces: None,
        };
        let got = self.cfg.backing.first_or(self.cfg.backing.mode, &mut |backing| {
            let kind = crate::backing::hot_kind(backing);
            let hot_path = store.hot_path(&kind, &id);
            // How much of its memory isn't zero is known once it is dumped.
            let loads = Loads::of_restore(backing, 0);
            let fork = room::of_server(self.cfg.room, backing, mem_mib, loads);
            // The new hot file is theirs, its successor's and each fork's.
            let fork = Claim::restoring(fork, backing, &hot_path);
            let ctx = PlanCtx {
                parent: &parent.id,
                source: &l.id,
                kind: &kind,
                hot_path: &hot_path,
                mem: mem_bytes,
                fork: &fork,
                forks: req.spawn,
            };
            let admitted = rules::admit(&mut host, &ctx).map_err(|e| host.refusal(e))?;
            Ok((admitted, kind, hot_path, fork))
        })?;
        if let Some(why) = &got.instead {
            crate::logln!(
                "propel-engine serve: checkpoint {}: its snapshot is in 4 KiB pages ({}): {why}",
                l.id,
                got.on
            );
        }
        let (admitted, kind, hot_path, fork) = got.it;
        let mem_plan = admitted.plan;
        let fork_rooms = admitted.fork_rooms;
        let (hot_file, taken) = match admitted.hot {
            NewHot::Fresh(f) => (f, None),
            NewHot::Parent(r) => (None, Some(r)),
        };
        let mut hot_guard = HotGuard {
            path: Some(&hot_path),
            parent: taken,
            touched: AtomicBool::new(false),
            kind: &kind,
            store,
            env: &env,
        };
        timings.admit = Some(ms(t));
        drop(host);
        if !mem_plan.is_fast() {
            crate::logln!(
                "propel-engine serve: checkpoint {}: short of room: {mem_plan}",
                l.id
            );
        }
        let t = Instant::now();
        let (staged, staging_room) = match admitted.dump {
            Some(staged) => (staged, None),
            None => self.stage_beside_hot(&kind, &op, mem_bytes, admitted.staging_room)?,
        };
        timings.stage = Some(ms(t));
        // What it is reported as: beside the hot tiers may be on disk too.
        let mem_plan = rules::MemPlan {
            staging: staged.dir().place(),
            ..mem_plan
        };
        // 1b. `prep` (GC, dropped caches) only when asked, and while the players still play: a server
        // too busy for it is refused before anyone is drained. It goes through all of the server's memory, so
        // without room for that it is left out: it only makes the snapshot smaller.
        let all_of_it = req.prep.then(|| instance::host::hold_all_of(self.run(), &l.id));
        if let Some(Err(e)) = &all_of_it {
            crate::logln!("propel-engine serve: snap {}: without its `prep`: {e}", l.id);
        }
        if let Some(Ok(_all_of_it)) = all_of_it {
            let t = Instant::now();
            let uds = l.dir.join(crate::fc::config::VSOCK_UDS);
            Control::connect(&uds, CONTROL_TIMEOUT)
                .and_then(|(mut c, _)| crate::vm::settle(&l.id, &mut c, self.cfg.backend, PREP_TIMEOUT))
                .map_err(|e| job_slot.over(&l).unwrap_or(e))?;
            timings.prep = Some(ms(t));
        }

        // 2. The slot for the successor alone, 3. its players drained and their reconnects held
        // (with nobody to transfer, new connections are held all the same: handed off).
        if let Some(e) = job_slot.over(&l) {
            return Err(e);
        }
        let succ_id = instance::instance_id();
        let reserved = self.pool.reserve(slot, &succ_id, &l.id)?;
        // New connections are held while the memory is written out and, through a disk, read
        // back; whatever ends the checkpoint earlier lets them go.
        let deadline = within();
        let snapshot_limit = crate::vmm::snapshot_timeout(mem_mib, staged.dir().is_on_disk());
        let hold_until = deadline + snapshot_limit * 2;
        let blink = Instant::now();
        let uds = l.dir.join(crate::fc::config::VSOCK_UDS);
        // A proxy has no `transfer` to send: its players are cut (by the hold below), and so are
        // those with no successor to reconnect to.
        let verb = carry_on
            .then(|| super::handoff::transfer_verb(&parent.guest.server.kind))
            .flatten();
        let handoff = verb.and_then(|verb| {
            super::handoff::drain(
                &reserved.gate,
                verb,
                |lines| send_transfers(&l.id, &uds, lines),
                super::handoff::DRAIN_TIMEOUT,
                deadline,
            )
        });
        let transferred = handoff.as_ref().map_or(0, |h| h.drained.transferred);
        timings.drain = handoff.as_ref().map(|h| h.drained.drain_ms);
        let held = handoff
            .is_none()
            .then(|| super::handoff::hold(&reserved.gate, hold_until));

        // 4. Its metadata frozen for the successor (a PUT from here is refused, not lost), then
        // the instance's thread pauses, snapshots and kills its VM into the staging. A kill
        // from here still finds it, even once its VM is gone.
        let over = || job_slot.over(&l).unwrap_or_else(|| not_running(&l));
        let (metadata, metadata_version) = self.freeze_mds(&l.id).ok_or_else(over)?;
        let _replacing = self.replacing(&l);
        // The instance's own room, held for its successor from before the pause: what its VM's
        // end frees goes to no build, warm or spawn meanwhile. Let go if it is refused.
        let room = carry_on
            .then(|| crate::instance::host::hold_room(self.run(), fork.clone()))
            .and_then(|r| {
                r.inspect_err(|e| crate::logln!("propel-engine serve: {succ_id}: its room isn't held: {e}"))
                    .ok()
            });
        let (tx, rx) = mpsc::channel();
        let job = Job {
            staging: staged.dir().clone(),
            own_of: mem_plan.takes_parent().then(|| hot_path.clone()),
            hold_until,
            done: tx,
        };
        job_slot.offer(job).map_err(|_| over())?;
        let wait = snapshot_limit + REPORT_MARGIN;
        let cap = match job_slot.report(&rx, wait) {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                // Refused before the pause, it is `ready` again (or it failed after, and is gone).
                self.thaw_mds(&l.id);
                return Err(e);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(over()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.thaw_mds(&l.id);
                return Err(PropelError::Internal(format!(
                    "{}: the checkpoint didn't report within {} s",
                    l.id,
                    wait.as_secs()
                )));
            }
        };
        // Its thread ends right after the report: reaped, its slot left to the reservation.
        self.kill_id(&l.id);
        timings.snapshot = Some(cap.snapshot_ms);
        // From here its VM is gone: a failure before the commit lists it `failed`.
        let failed = |e: PropelError| {
            crate::logln!(
                "propel-engine serve: checkpoint of {} failed after the pause: {e}",
                l.id
            );
            self.list_exited(propel_proto::api::Instance {
                state: propel_proto::api::InstanceState::Failed,
                error: Some(e.to_object()),
                pid: None,
                ..r.instance.clone()
            });
            e
        };

        // 5. The hot tier.
        let t = Instant::now();
        let hot = self
            .fill_hot(
                hot_file,
                &hot_guard,
                &hot_path,
                staged.dump(&cap.files),
                cap.own.as_deref(),
                &parent,
            )
            .map_err(&failed)?;
        timings.hot = Some(ms(t));
        // The staging copy is gone (or is the tmpfs hot tier now, which RAM counts itself).
        drop(staging_room);

        // 6. The commit: the vmstate into the store, the manifest written last.
        let t = Instant::now();
        let snap_staging = store.snapshot_staging(&op);
        std::fs::create_dir_all(&snap_staging)
            .map_err(|e| failed(PropelError::io("create", &snap_staging, e)))?;
        let snap_guard = RemoveOnDrop::new(&snap_staging);
        let vmstate = snap_staging.join(crate::store::VMSTATE);
        let vmstate_digest = staging::keep(&cap.files.vmstate, &vmstate).map_err(&failed)?;
        let mut stats = BTreeMap::new();
        for (k, v) in [
            ("admit", timings.admit),
            ("stage", timings.stage),
            ("drain", timings.drain),
            ("prep", timings.prep),
            ("snapshot", timings.snapshot),
            ("hot", timings.hot),
        ] {
            if let Some(v) = v {
                stats.insert(k.to_owned(), v);
            }
        }
        let m = rules::manifest(
            &parent,
            Captured {
                id: id.clone(),
                name: name.clone(),
                instance: &l.id,
                vmstate: vmstate_digest,
                mem_bytes: hot.bytes,
                nonzero_bytes: hot.nonzero_bytes,
                hot_kind: kind.clone(),
                hot_path: &hot_path,
                plan: mem_plan,
                changed_bytes: hot.changed_bytes,
                log_offset: cap.log_offset,
                guest_uptime_ms: cap.uptime_ms,
                slot,
                metadata_version,
                timings: stats,
                now: jiff::Timestamp::now(),
            },
        )
        .map_err(&failed)?;
        crate::snapshots::commit(store, &snap_staging, &m).map_err(&failed)?;
        snap_guard.disarm();
        // Its disk tier is written whatever happens next: a successor or a fork that fails must
        // never leave it hot-only (unevictable, and gone with a reboot).
        let disk_after = DiskAfter {
            disk: crate::snapshots::disk_pending(&m).then(|| self.disk.clone()),
            id: m.id.clone(),
        };
        hot_guard.disarm();
        timings.commit = Some(ms(t));
        crate::logln!(
            "propel-engine serve: checkpoint {} → {} ({name}): {transferred} player(s) held",
            l.id,
            m.id
        );

        // 7. The successor, restored from the new snapshot into the reserved slot, its timeout
        // starting now.
        let t = Instant::now();
        let deadline = within();
        if carry_on {
            reserved.gate.hand_off(deadline);
        }
        let k = Knobs {
            clock_offset_ms: r.clock_offset_ms,
            clock_from: r.clock_from,
            inject_entropy: r.inject_entropy,
            wait_ready: true,
            timeout_ms: req.timeout_ms,
            started_mono_ns: started,
            deadline: Some(deadline),
        };
        let mut plan = None;
        let successor = if carry_on {
            let plan = plan.insert(self.plan(&m.id, false, Some(deadline), 0).map_err(&failed)?);
            // `spec` pushes past the snapshot's own version (the frozen one).
            let spec = SpawnSpec {
                id: succ_id,
                owner: r.instance.owner.clone(),
                metadata: metadata.clone(),
                created_at: Some(r.instance.created_at.clone()),
                ..self.spec(plan, r.instance.name.clone(), Some(slot), &k)
            };
            // Its network group's member is the successor from now on.
            let succ = spec.id.clone();
            self.groups.rename(&l.id, &succ);
            // Admitted ahead of every queued spawn, into the room held for it.
            let turn = self
                .gate
                .turn(Some(deadline), Order::WithRoom)
                .inspect_err(|_| self.groups.forget(&succ))
                .map_err(&failed)?;
            let (_, rx) = self
                .launch(
                    spec,
                    Some(turn),
                    Some(reserved),
                    room,
                    Some(deadline),
                    Some(&l.id),
                )
                .inspect_err(|_| {
                    // Never started, and its predecessor's VM is gone (or it was killed): neither
                    // is a member any more.
                    self.groups.forget(&succ);
                })?;
            // Its thread pins the tier again under the turn it holds.
            plan.unpin();
            let mut successor = rx.recv().unwrap_or_else(|_| {
                Err(PropelError::Internal(
                    "the checkpoint's successor ended without a report".into(),
                ))
            })?;
            if let Some(h) = handoff {
                let d = h.done();
                successor.transferred = Some(d.transferred);
                successor.timings_ms.drain = Some(d.drain_ms);
            }
            if let Some(h) = held {
                h.done();
            }
            timings.restore = Some(ms(t));
            timings.blink = Some(ms(blink));
            Some(successor)
        } else {
            // Nothing follows it: its slot is free again (the clients it held closed), and its
            // network group has a member less.
            drop(held);
            drop(reserved);
            self.groups.forget(&l.id);
            None
        };

        // A dump left on disk goes now: unlinked already, freeing its blocks takes a moment no
        // player waits for.
        drop(staged);

        // 8. The forks: fresh instances of the new snapshot, all or none. Their failure is
        // reported beside what was made (the snapshot and the successor stay).
        let mut fork_error = None;
        let deadline = within();
        let fork = || {
            let mut plan = match plan {
                Some(p) => p,
                None => self.plan(&m.id, false, Some(deadline), 0)?,
            };
            let k = Knobs {
                wait_ready: true,
                started_mono_ns: instance::mono_ns(),
                deadline: Some(deadline),
                ..k
            };
            let claim = self.claim_names(Some(&name), req.spawn);
            let specs = claim
                .names
                .iter()
                .map(|n| SpawnSpec {
                    metadata: metadata.clone(),
                    ..self.spec(&plan, Some(n.clone()), None, &k)
                })
                .collect();
            // Each fork takes over the room held for it.
            self.start_all(specs, fork_rooms, &k, &mut plan)
        };
        let forks = if req.spawn == 0 {
            // With the successor's plan, which would keep the disk tier waiting.
            drop(fork);
            Vec::new()
        } else {
            fork().unwrap_or_else(|e| {
                crate::logln!("propel-engine serve: checkpoint {}: forks: {e}", m.id);
                fork_error = Some(e.to_object());
                Vec::new()
            })
        };
        // 9. The disk tier, only now: compressing beside the successor's and the forks'
        // restores would double their page-fault latency.
        drop(disk_after);
        timings.total = Some(ms(t0));
        let snapshot = super::convert::snapshot(store, &m, &self.cfg.host, jiff::Timestamp::now());
        crate::logln!(
            "propel-engine serve: checkpoint {} → {}: {}, {} fork(s), {:.1} ms in all",
            l.id,
            m.id,
            successor.as_ref().map_or("no successor".to_owned(), |s| format!(
                "successor {} ready, blink {:.1} ms",
                s.id,
                timings.blink.unwrap_or_default()
            )),
            forks.len(),
            timings.total.unwrap_or_default()
        );
        Ok(CheckpointResponse {
            snapshot,
            instance: successor,
            forks,
            fork_error,
            transferred,
            timings_ms: timings,
            memory: Some(mem_plan.to_api(hot.changed_bytes)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> (Job, mpsc::Receiver<std::result::Result<Capture, PropelError>>) {
        let (tx, rx) = mpsc::channel();
        let job = Job {
            staging: StagingDir::new("/x"),
            own_of: None,
            hold_until: Instant::now(),
            done: tx,
        };
        (job, rx)
    }

    fn listed() -> Listed {
        Listed {
            id: "ins_x".into(),
            dir: "/x".into(),
            record: None,
            live: true,
        }
    }

    #[test]
    fn a_checkpoint_that_small_pages_would_help_is_refused_by_that() {
        let short = |resource: &str| PropelError::CapacityExhausted {
            unit: "pages".into(),
            resource: resource.into(),
            need: 2,
            available: 1,
            retry_after_s: 1,
        };
        let pieces = || Some(short("memory (the host could make only 1 of 2 2 MiB pages)"));
        assert_eq!(refusal(short("RAM"), pieces()), pieces().unwrap());
        assert_eq!(refusal(short("RAM"), None), short("RAM"));
        // Any other end is told as it is.
        let gone = || PropelError::internal("the server is gone");
        assert_eq!(refusal(gone(), pieces()), gone());
    }

    #[test]
    fn a_slot_hands_one_job_to_its_thread_and_refuses_once_closed() {
        let slot = Slot::default();
        assert!(!slot.offered() && slot.over(&listed()).is_none());
        let (j, rx) = job();
        slot.offer(j).unwrap();
        assert!(slot.offered());
        // The thread takes it and answers; a request that gave up makes `finish` say so.
        let taken = slot.take().unwrap();
        assert!(!slot.offered() && slot.take().is_none());
        drop(rx);
        assert!(!taken.finish(Err(PropelError::Internal("x".into()))));

        // The thread ends with a job waiting: its request sees the sender go at once.
        let (j, rx) = job();
        slot.offer(j).unwrap();
        slot.close(None);
        assert_eq!(slot.over(&listed()), Some(not_running(&listed())));
        assert!(!slot.offered());
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        // A job offered after it ended is given back, never left for nobody.
        let (j, _rx) = job();
        assert!(slot.offer(j).is_err());
        assert!(!slot.offered());
    }

    /// What a slow store still has of its memory may take longer than any dump.
    #[test]
    fn a_checkpoint_that_its_thread_works_on_is_waited_for() {
        let within = Duration::from_millis(20);
        let slot = Slot::default();
        let (j, rx) = job();
        slot.offer(j).unwrap();
        let taken = slot.take().unwrap();
        let late = std::thread::spawn(move || {
            std::thread::sleep(within * 5);
            taken.finish(Err(PropelError::Internal("done".into())))
        });
        let r = slot.report(&rx, within).unwrap();
        assert!(r.unwrap_err().to_string().contains("done"));
        assert!(late.join().unwrap(), "somebody waited for it");

        // One that is dropped is over, and one that nobody took is taken back.
        let (j, rx) = job();
        slot.offer(j).unwrap();
        let taken = slot.take();
        let late = std::thread::spawn(move || {
            std::thread::sleep(within * 5);
            drop(taken);
        });
        let r = slot.report(&rx, within);
        assert_eq!(r.unwrap_err(), mpsc::RecvTimeoutError::Disconnected);
        late.join().unwrap();
        let (j, rx) = job();
        slot.offer(j).unwrap();
        let r = slot.report(&rx, within);
        assert_eq!(r.unwrap_err(), mpsc::RecvTimeoutError::Timeout);
        assert!(!slot.offered());
    }

    /// Its VM goes only after that, and with it whatever its request waits for: that one finds the reason.
    #[test]
    fn a_checkpoint_of_a_crashed_server_says_what_it_crashed_of() {
        let slot = Slot::default();
        let gone = PropelError::RemoteFetchFailed {
            message: "the store is gone".into(),
            chunk: Some(7),
        };
        let (j, rx) = job();
        slot.offer(j).unwrap();
        slot.close(Some(gone.clone()));
        assert!(rx.recv().is_err());
        assert_eq!(slot.over(&listed()), Some(gone.clone()));
        // Its thread ends a moment later.
        slot.close(None);
        assert_eq!(slot.over(&listed()), Some(gone));
    }

    #[test]
    fn an_offer_wakes_the_waiting_thread_at_once() {
        let slot = Slot::default();
        let thread = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                let t = Instant::now();
                loop {
                    let heard = crate::bell::heard();
                    if slot.offered() {
                        return t.elapsed();
                    }
                    crate::bell::wait(heard, Duration::from_secs(60));
                }
            })
        };
        let (j, _rx) = job();
        slot.offer(j).unwrap();
        let after = thread.join().unwrap();
        assert!(after < Duration::from_secs(30), "{after:?}");
    }

    /// A checkpoint that ends before its commit: a fresh hot file is removed, a parent's goes back
    /// to it — but once written to, it is nobody's memory any more.
    #[test]
    fn the_guard_gives_a_hot_tier_back_until_it_is_written() {
        use crate::snapshots::hot::PlainDirs;
        use crate::snapshots::tests::{Fx, on_hugetlbfs};
        let fx = Fx::new();
        let s = &fx.store;
        let mut p = fx.with_disk(Some("p"), 1, 1);
        let from = on_hugetlbfs(&fx, &mut p);
        let memory = std::fs::read(&from).unwrap();
        let to = s.hugetlb_hot("snp_NEW");
        let guard = |parent, touched| HotGuard {
            path: Some(&to),
            parent,
            touched: AtomicBool::new(touched),
            kind: &HotKind::Hugetlbfs,
            store: s,
            env: &PlainDirs,
        };
        let take = || Some(snapshots::rehome_take(s, &p.id, "ins_x", &to).unwrap().unwrap());

        drop(guard(take(), false));
        assert!(!to.exists() && std::fs::read(&from).unwrap() == memory);
        assert_eq!(snapshots::load(s, &p.id).unwrap(), p);

        // Committed: the file is the new snapshot's.
        let mut g = guard(take(), true);
        g.disarm();
        drop(g);
        assert!(to.exists() && !from.exists());
        std::fs::rename(&to, &from).unwrap();
        snapshots::write_manifest(s, &p).unwrap();

        drop(guard(take(), true));
        assert!(!to.exists() && !from.exists(), "half rewritten: removed");
        let now = snapshots::load(s, &p.id).unwrap();
        assert!(now.artifacts.mem.tiers.hot.is_none() && snapshots::disk_ready(&now));

        std::fs::write(&to, b"x").unwrap();
        drop(guard(None, false));
        assert!(!to.exists());
    }

    #[test]
    fn a_finished_job_reaches_its_waiting_request() {
        let (j, rx) = job();
        assert!(j.finish(Err(PropelError::Internal("refused".into()))));
        assert!(matches!(rx.recv(), Ok(Err(PropelError::Internal(m))) if m == "refused"));
    }
}
