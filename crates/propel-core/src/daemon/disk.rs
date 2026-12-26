//! Background disk tiers (spec §5.4 step 11): the daemon commits a snapshot once its hot tier is
//! in place, then compresses the hot file into the disk tier in the background.
//!
//! One job per snapshot. `snapshots rm` cancels that snapshot's job and `prune` and shutdown
//! cancel them all — each waits for the job to stop (within one page), and a cancelled job leaves
//! no chunk file behind. The manifest still says `pending`, so the next start (or the end of a
//! prune) resumes it. A shutdown after which the hot tier may be gone finishes those of checkpoints
//! instead ([`super::ending`]); one cut off all the same leaves a checkpoint that can't start, which
//! [`super::sweep`] removes.
//!
//! A job is zstd-1 on 4 threads ([`crate::chunks::write_chunks_parallel`]): a 2 GiB guest in
//! ~0.4 s on an idle host. It never competes with live VMs ([`Placement`]): where an idle cgroup
//! can be made (`cpu.idle = 1`, beside the instances' cgroups) it runs in a helper process
//! there (`propel-engine debug compress`), which only gets CPU no VM wants; elsewhere on the
//! daemon's threads at nice 19 (on macOS in the utility class). And it waits while a restore is in flight ([`Restores`]): between
//! pages on threads, the helper stopped (`SIGSTOP`) until the restores are done.
//!
//! The disk tier of a base is there with it ([`crate::build::layered`]): whoever makes one has it compressed
//! the same way ([`DiskJobs::compress`]).
//!
//! A job that fails (the disk is full, mostly) is tried again when somebody asks for it (a push, a request
//! short of room), after an `rm` or a `prune` and by the next daemon, not by itself: each try reads all of the
//! memory. Until then the daemon knows why ([`DiskJobs::failure`]) and answers it for `pending`
//! ([`DiskJobs::shown`]). The manifest isn't changed for that, as a full disk may refuse it.
//!
//! A tier written makes its idle hot tier evictable: [`DiskJobs::on_written`] tells the daemon,
//! whose capacity gate lets a request waiting for room try again.

use crate::behind::rank;
use crate::chunks::ChunkIndex;
use crate::manifest::{DiskTierState, Manifest};
use crate::snapshots;
use crate::store::Store;
use crate::{PropelError, Result};
use propel_proto::api::Snapshot;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often a paused job looks for its cancel (and a helper's job for its exit).
const POLL: Duration = Duration::from_millis(10);

/// Where a disk tier's compression runs.
#[derive(Debug, Clone)]
pub enum Placement {
    /// The daemon's own threads, behind all other work when `nice` (tests: as they are).
    Threads { nice: bool },
    /// A helper process (`exe debug compress`), moved into `cgroup` before it runs: an idle
    /// cgroup ([`crate::fc::cgroup::IdleCgroup`]).
    #[cfg(target_os = "linux")]
    Helper {
        exe: PathBuf,
        cgroup: crate::fc::cgroup::IdleCgroup,
    },
}

impl Placement {
    /// The daemon's: a helper in `<cgroup root>/propel/disk` (`cpu.idle = 1`) when `cgroup` and
    /// the kernel allow it, else its threads at nice 19 (logged).
    pub fn for_daemon(cgroup: bool) -> Placement {
        #[cfg(target_os = "linux")]
        if cgroup {
            let root = std::path::Path::new(crate::fc::cgroup::CGROUP_ROOT);
            match crate::fc::cgroup::IdleCgroup::create(root, crate::fc::cgroup::DISK) {
                Ok(cg) => {
                    return Placement::Helper {
                        // The running binary, even once an upgrade replaced its file.
                        exe: PathBuf::from("/proc/self/exe"),
                        cgroup: cg,
                    };
                }
                Err(e) => crate::logln!(
                    "propel-engine serve: disk tiers compress at nice 19 in the daemon's cgroup (no idle cgroup: {e})"
                ),
            }
        }
        let _ = cgroup;
        Placement::Threads { nice: true }
    }

    /// An idle cgroup's `cpu.idle` (`false` while a rush needs its jobs done: they then weigh
    /// as any cgroup does). Threads rank themselves ([`rank`]).
    fn set_idle(&self, idle: bool) {
        #[cfg(target_os = "linux")]
        if let Placement::Helper { cgroup, .. } = self
            && let Err(e) = cgroup.set_idle(idle)
        {
            crate::logln!("propel-engine serve: {}: cpu.idle: {e}", cgroup.path.display());
        }
        let _ = idle;
    }
}

/// The restores in flight (spawns, resets, wakes, a checkpoint's successor and forks): while
/// any runs, disk-tier compression waits, so a restore's page faults never queue behind it —
/// unless a request short of room is waiting for a disk tier to finish ([`DiskJobs::rush`]):
/// a hot tier can only be evicted once its disk tier is written.
#[derive(Debug, Default)]
pub struct Restores {
    n: Mutex<Counts>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct Counts {
    restores: u32,
    rushes: u32,
}

/// One restore in flight; its drop ends it.
#[derive(Debug)]
pub struct Restoring(Arc<Restores>);

impl Drop for Restoring {
    fn drop(&mut self) {
        let mut n = self.0.lock();
        n.restores = n.restores.saturating_sub(1);
        self.0.cv.notify_all();
    }
}

/// Compression that somebody waits for ([`DiskJobs::hurry`]); its drop ends it.
#[derive(Debug)]
pub struct Rushing<'a>(&'a DiskJobs);

impl Drop for Rushing<'_> {
    fn drop(&mut self) {
        let mut n = self.0.restores.lock();
        n.rushes = n.rushes.saturating_sub(1);
        if n.rushes == 0 {
            self.0.placement.set_idle(true);
        }
        self.0.restores.cv.notify_all();
    }
}

impl Restores {
    fn lock(&self) -> MutexGuard<'_, Counts> {
        self.n.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A restore starts: compression waits until the returned guard (and every other) drops.
    pub fn begin(self: &Arc<Self>) -> Restoring {
        self.lock().restores += 1;
        Restoring(self.clone())
    }

    /// Whether compression waits now: a restore is in flight and no rush overrides it.
    pub fn active(&self) -> bool {
        let n = self.lock();
        n.restores > 0 && n.rushes == 0
    }

    /// Whether any restore is in flight, a rush or not.
    pub fn in_flight(&self) -> bool {
        self.lock().restores > 0
    }

    /// Returns once compression may go on ([`Restores::active`] false), or at once when
    /// `cancel` is set. Whether a rush is on.
    pub fn wait_idle(&self, cancel: &AtomicBool) -> bool {
        let mut n = self.lock();
        while n.restores > 0 && n.rushes == 0 && !cancel.load(Ordering::SeqCst) {
            n = self
                .cv
                .wait_timeout(n, POLL)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        n.rushes > 0
    }
}

#[derive(Debug)]
struct Job {
    generation: u64,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Called after each disk tier written.
type OnWritten = Box<dyn Fn() + Send + Sync>;

/// The running disk-tier jobs.
pub struct DiskJobs {
    store: Store,
    jobs: Mutex<BTreeMap<String, Job>>,
    /// Why the last job of a snapshot failed, by id. Noted before the job goes from `jobs`.
    failed: Mutex<BTreeMap<String, String>>,
    next: AtomicU64,
    placement: Placement,
    restores: Arc<Restores>,
    written: Mutex<Option<OnWritten>>,
}

impl std::fmt::Debug for DiskJobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskJobs")
            .field("store", &self.store)
            .field("jobs", &self.jobs)
            .field("placement", &self.placement)
            .finish_non_exhaustive()
    }
}

impl DiskJobs {
    pub fn new(store: Store, placement: Placement) -> Arc<DiskJobs> {
        Arc::new(DiskJobs {
            store,
            jobs: Mutex::new(BTreeMap::new()),
            failed: Mutex::new(BTreeMap::new()),
            next: AtomicU64::new(0),
            placement,
            restores: Arc::new(Restores::default()),
            written: Mutex::new(None),
        })
    }

    /// Calls `f` each time a disk tier is written (its hot tier can be evicted from then on).
    pub fn on_written(&self, f: OnWritten) {
        *self.written.lock().unwrap_or_else(|p| p.into_inner()) = Some(f);
    }

    /// The restores in flight, which jobs wait for.
    pub fn restores(&self) -> &Arc<Restores> {
        &self.restores
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Job>> {
        self.jobs.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn failures(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        self.failed.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Why snapshot `id`'s disk tier couldn't be written, until it is tried again.
    pub fn failure(&self, id: &str) -> Option<String> {
        self.failures().get(id).cloned()
    }

    /// How many disk tiers couldn't be written.
    pub fn failed(&self) -> u32 {
        u32::try_from(self.failures().len()).unwrap_or(u32::MAX)
    }

    /// Tries those again that couldn't be written: there may be room for them now.
    pub fn retry_failed(self: &Arc<Self>) {
        let ids: Vec<String> = self.failures().keys().cloned().collect();
        for id in ids {
            self.start(&id);
        }
    }

    /// Whether snapshot `id`'s disk tier is being written.
    pub fn is_running(&self, id: &str) -> bool {
        self.lock().contains_key(id)
    }

    /// `s` as the API answers it: a disk tier that couldn't be written is `failed`, with the `error`.
    pub fn shown(&self, mut s: Snapshot) -> Snapshot {
        let id = s.manifest.get("id").and_then(Value::as_str).unwrap_or_default();
        let failure = self.failure(id);
        let disk = s
            .manifest
            .get_mut("artifacts")
            .and_then(|a| a.pointer_mut("/mem/tiers/disk"));
        if let (Some(why), Some(disk)) = (failure, disk)
            && disk["state"] == DiskTierState::Pending.as_str()
        {
            disk["state"] = DiskTierState::Failed.as_str().into();
            disk["error"] = why.into();
        }
        s
    }

    /// Starts snapshot `id`'s disk tier, unless it is already being written.
    pub fn start(self: &Arc<Self>, id: &str) {
        let mut g = self.lock();
        if g.contains_key(id) {
            return;
        }
        self.failures().remove(id);
        let generation = self.next.fetch_add(1, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        let (me, owned, flag) = (self.clone(), id.to_owned(), cancel.clone());
        let handle = std::thread::Builder::new()
            .name(format!("disk-{}", crate::store::op_suffix(id)))
            .spawn(move || me.run(&owned, &flag, generation));
        match handle {
            Ok(h) => {
                g.insert(
                    id.to_owned(),
                    Job {
                        generation,
                        cancel,
                        handle: Some(h),
                    },
                );
            }
            Err(e) => {
                crate::logln!("propel-engine serve: {id}: disk tier not started: {e}");
                self.failures()
                    .insert(id.to_owned(), format!("no thread for it: {e}"));
            }
        }
    }

    fn run(&self, id: &str, cancel: &AtomicBool, generation: u64) {
        if matches!(self.placement, Placement::Threads { nice: true }) {
            rank(false);
        }
        let compress = |mem: &Path, out: &Path, c: &AtomicBool| self.compress(mem, out, c);
        match snapshots::finish_disk_tier(&self.store, id, cancel, &compress) {
            Ok(r) => {
                crate::logln!(
                    "propel-engine serve: {id}: disk tier written ({} bytes, {:.0} ms)",
                    r.bytes,
                    r.ms
                );
                if let Some(f) = &*self.written.lock().unwrap_or_else(|p| p.into_inner()) {
                    f();
                }
            }
            Err(_) if cancel.load(Ordering::SeqCst) => {}
            Err(e) => {
                crate::logln!("propel-engine serve: {id}: disk tier failed: {e}");
                // Not of one that was removed meanwhile, or that has its disk tier.
                if snapshots::load(&self.store, id).is_ok_and(|m| snapshots::disk_pending(&m)) {
                    let why = match e {
                        PropelError::Internal(why) => why,
                        e => e.to_string(),
                    };
                    self.failures().insert(id.to_owned(), why);
                }
            }
        }
        let mut g = self.lock();
        if g.get(id).is_some_and(|j| j.generation == generation) {
            g.remove(id);
        }
    }

    /// Compresses as every job does ([`snapshots::Compress`]): behind all other work, and not while a
    /// restore is in flight. Threads have their nice value from the calling one.
    pub fn compress(&self, mem: &Path, out: &Path, cancel: &AtomicBool) -> Result<ChunkIndex> {
        match &self.placement {
            Placement::Threads { nice } => {
                // Called on each compression thread before a page.
                let pause = || {
                    let rushed = self.restores.wait_idle(cancel);
                    if *nice && cfg!(target_os = "macos") {
                        rank(rushed);
                    }
                };
                snapshots::compress_here(mem, out, cancel, &pause)
            }
            #[cfg(target_os = "linux")]
            Placement::Helper { exe, cgroup } => {
                helper::compress(exe, Some(cgroup), mem, out, cancel, &self.restores)
            }
        }
    }

    /// Somebody waits for what is compressed: until the returned value goes, it doesn't wait for restores
    /// and, in its idle cgroup, gets CPU at a normal weight.
    pub fn hurry(&self) -> Rushing<'_> {
        let mut n = self.restores.lock();
        if n.rushes == 0 {
            self.placement.set_idle(false);
        }
        n.rushes += 1;
        self.restores.cv.notify_all();
        Rushing(self)
    }

    /// Stops snapshot `id`'s job, if any, and waits for it.
    pub fn cancel(&self, id: &str) {
        let job = self.lock().remove(id);
        if let Some(j) = job {
            Self::stop(j);
        }
        self.failures().remove(id);
    }

    /// Stops every job and waits for them; returns the snapshots they were writing.
    pub fn cancel_all(&self) -> Vec<String> {
        self.cancel_all_but(&[])
    }

    /// [`DiskJobs::cancel_all`], but for the jobs of the snapshots in `keep`.
    pub fn cancel_all_but(&self, keep: &[String]) -> Vec<String> {
        let jobs: BTreeMap<String, Job> = {
            let mut g = self.lock();
            let (kept, jobs) = std::mem::take(&mut *g)
                .into_iter()
                .partition(|(id, _)| keep.contains(id));
            *g = kept;
            jobs
        };
        let ids = jobs.keys().cloned().collect();
        for (_, j) in jobs {
            Self::stop(j);
        }
        self.failures().retain(|id, _| keep.contains(id));
        ids
    }

    fn stop(mut j: Job) {
        j.cancel.store(true, Ordering::SeqCst);
        if let Some(h) = j.handle.take() {
            let _ = h.join();
        }
    }

    /// Finishes the disk tiers of `ids` now (each job started if none runs — say a previous
    /// one failed) and in a hurry ([`DiskJobs::hurry`]), until every one of them ended or `wait` passed.
    /// Whether they all ended.
    pub fn rush(self: &Arc<Self>, ids: &[String], wait: Duration) -> bool {
        let running = || {
            let g = self.lock();
            ids.iter().any(|id| g.contains_key(id))
        };
        for id in ids {
            self.start(id);
        }
        if !running() {
            return true;
        }
        let _rushing = self.hurry();
        let until = Instant::now() + wait;
        while running() {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(POLL);
        }
        true
    }

    /// Waits for `m`'s disk tier, up to `wait` and while `go_on`. Without a job it gets one, also if its last
    /// one failed: how the one waited for fails is the answer.
    pub fn written(
        self: &Arc<Self>,
        m: &Manifest,
        wait: Duration,
        go_on: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let id = &m.id;
        let shown = m.name.as_deref().unwrap_or(id);
        let until = Instant::now() + wait;
        let mut tried = false;
        loop {
            go_on()?;
            // In this order: a job has noted how it failed before it goes.
            let running = self.is_running(id);
            let failure = self.failure(id).filter(|_| tried);
            if !snapshots::disk_pending(&snapshots::load(&self.store, id)?) {
                return Ok(());
            }
            if let Some(why) = failure {
                return Err(PropelError::Internal(format!(
                    "{shown}'s copy on disk couldn't be written: {why}. Free some space if the disk is full, then \
                     try again"
                )));
            }
            if Instant::now() >= until {
                return Err(PropelError::Internal(format!(
                    "{shown}'s copy on disk is still being written after {} s",
                    wait.as_secs()
                )));
            }
            if !running {
                self.start(id);
            }
            tried = true;
            std::thread::sleep(POLL);
        }
    }

    /// Finishes the disk tiers of `left`, checkpoints that are only in RAM, as the daemon stops: until they are
    /// written, or `until`. What isn't written by then is cut off, and the log says what that means.
    pub fn finish(self: &Arc<Self>, left: &[Manifest], until: Instant) {
        let shown = |m: &Manifest| format!("{} ({})", m.name.as_deref().unwrap_or_default(), m.id);
        for m in left {
            crate::logln!(
                "propel-engine serve: checkpoint {}: finishing its copy to disk before the stop",
                shown(m)
            );
        }
        let ids: Vec<String> = left.iter().map(|m| m.id.clone()).collect();
        self.rush(&ids, until.saturating_duration_since(Instant::now()));
        self.cancel_all();
        for m in left {
            if snapshots::load(&self.store, &m.id).is_ok_and(|m| snapshots::disk_pending(&m)) {
                crate::logln!(
                    "propel-engine serve: checkpoint {}: stays only in RAM: it is lost if the machine goes off before \
                     the daemon runs again",
                    shown(m)
                );
            }
        }
    }

    /// Jobs running now.
    pub fn pending(&self) -> u32 {
        u32::try_from(self.lock().len()).unwrap_or(u32::MAX)
    }

    /// Starts a job for every snapshot whose disk tier is pending and whose hot file is there
    /// (a previous daemon's, or one a prune paused). Returns how many started.
    pub fn resume(self: &Arc<Self>) -> u32 {
        let mut n = 0;
        for m in snapshots::list(&self.store)
            .unwrap_or_default()
            .into_iter()
            .filter_map(snapshots::Entry::ok)
        {
            if snapshots::disk_pending(&m) && snapshots::hot_state(&m) == snapshots::HotState::Present {
                self.start(&m.id);
                n += 1;
            }
        }
        n
    }

    /// Waits for every job to finish on its own (tests).
    #[cfg(test)]
    pub fn wait(&self) {
        while self.pending() > 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// The helper process side (Linux).
#[cfg(target_os = "linux")]
pub mod helper {
    use super::{POLL, Restores};
    use crate::chunks::ChunkIndex;
    use crate::fc::cgroup::IdleCgroup;
    use crate::{PropelError, Result};
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// [`crate::snapshots::Compress`] by `exe debug compress --src MEM --out OUT --index …`,
    /// placed in `cgroup` before it runs and killed with the thread that started it (or a
    /// cancel). Stopped (`SIGSTOP`) while `restores` are in flight, continued after.
    pub fn compress(
        exe: &Path,
        cgroup: Option<&IdleCgroup>,
        mem: &Path,
        out: &Path,
        cancel: &AtomicBool,
        restores: &Restores,
    ) -> Result<ChunkIndex> {
        use std::os::fd::AsRawFd;
        // A temp sibling, so a sweep finds it should the daemon die before it is removed.
        let index = crate::fsx::temp_sibling(&out.with_file_name(crate::store::MEM_INDEX));
        let _index = crate::fsx::RemoveOnDrop::new(&index);
        let procs = cgroup
            .map(|c| {
                let p = c.procs_file();
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&p)
                    .map_err(|e| PropelError::io("open", &p, e))
            })
            .transpose()?;
        let fd = procs.as_ref().map(AsRawFd::as_raw_fd);
        let mark = crate::oom::marking(crate::oom::Who::Writer);
        let mut cmd = std::process::Command::new(exe);
        cmd.arg0("propel-engine")
            .args(["debug", "compress", "--src"])
            .arg(mem)
            .arg("--out")
            .arg(out)
            .arg("--index")
            .arg(&index)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            // Its one line on why it failed.
            .stderr(std::process::Stdio::piped());
        // SAFETY: between fork and exec only async-signal-safe calls, nothing allocated: the
        // death signal, then `0` written to the cgroup's (already open) `cgroup.procs`, which
        // moves this process in.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(fd) = fd
                    && libc::write(fd, b"0".as_ptr().cast(), 1) != 1
                {
                    return Err(std::io::Error::last_os_error());
                }
                mark();
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| PropelError::io("run", exe, e))?;
        drop(procs);
        let pid = i32::try_from(child.id()).unwrap_or(i32::MAX);
        let mut stopped = false;
        let status = loop {
            if let Some(st) = child
                .try_wait()
                .map_err(|e| PropelError::io("wait for", exe, e))?
            {
                break st;
            }
            if cancel.load(Ordering::SeqCst) {
                // SIGKILL ends it stopped or not.
                let _ = child.kill();
                let _ = child.wait();
                return Err(PropelError::Internal("the compression was cancelled".into()));
            }
            let pause = restores.active();
            if pause != stopped {
                // SAFETY: a signal to our own child, not yet reaped.
                unsafe { libc::kill(pid, if pause { libc::SIGSTOP } else { libc::SIGCONT }) };
                stopped = pause;
            }
            std::thread::sleep(POLL);
        };
        if !status.success() {
            let mut said = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut said);
            }
            // As any command says it: `error[internal]: …`.
            let why = said.lines().rfind(|l| !l.is_empty());
            return Err(PropelError::Internal(match why {
                Some(why) => why.trim_start_matches("error[internal]: ").to_owned(),
                None => format!("the compression helper ({}) exited with {status}", exe.display()),
            }));
        }
        let raw = std::fs::read(&index).map_err(|e| PropelError::io("read", &index, e))?;
        ChunkIndex::from_json(&raw).map_err(|e| PropelError::Internal(format!("{}: {e}", index.display())))
    }
}

/// `propel-engine debug compress`: a helper's own side — `src` compressed into `out` (4 threads)
/// and its index's JSON written to `index`.
pub fn compress_file(
    src: &std::path::Path,
    out: &std::path::Path,
    index: &std::path::Path,
) -> crate::Result<()> {
    let ix = snapshots::compress_now(src, out, &AtomicBool::new(false))?;
    std::fs::write(index, ix.to_json()).map_err(|e| crate::PropelError::io("write", index, e))
}

#[cfg(test)]
mod tests;
