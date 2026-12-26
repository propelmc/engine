//! The VM typestate (spec §3.1): **pause → snapshot → kill, never resume in place**.
//!
//! An in-place resume let guest clocks jump and tripped Paper's watchdog, Hikari and CoreProtect
//! ([H] finding 2), so the type system rules it out: a [`RunningVm`] can only be paused or killed,
//! and a [`PausedVm`] can only be snapshotted-and-killed or killed. Both consume the VM (`self:
//! Box<Self>`), so nothing can touch it afterwards, and no method — on either trait or anywhere
//! in the Firecracker client — moves a paused VM back to running. `tests/typestate.rs` proves it
//! with `trybuild` compile-fail cases; a source grep keeps Firecracker's in-place resume state
//! string out of the codebase.

use crate::error::duration_ms;
use crate::first::First;
use crate::mc::slp::SlpResult;
use crate::vsock::Control;
use crate::{PropelError, Result};
use propel_proto::control::PrepResult;
use propel_proto::guest::LaunchEgress;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

#[cfg(unix)]
pub mod host;

/// The backend that runs microVMs on this system.
pub const MICROVMS: propel_proto::api::BackendId = if cfg!(target_os = "macos") {
    propel_proto::api::BackendId::Hvf
} else {
    propel_proto::api::BackendId::Firecracker
};

/// What the guest does before `backend` writes its memory down. On macOS that also decides what its
/// clones give back: they are backed by pages of 16 KiB there, not of 2 MiB.
pub fn prep(backend: propel_proto::api::BackendId) -> propel_proto::control::Op {
    propel_proto::control::Op::Prep {
        gc: true,
        drop_caches: true,
        tidy: backend == propel_proto::api::BackendId::Hvf,
    }
}

/// Has the guest of the live instance `id`, over its `control`, do its [`prep`] before its memory is
/// saved, for up to `within`: the one rule for every snapshot of a server that is in use (a build's own
/// server has to do it, or the build fails).
///
/// `server_busy` when it takes longer: that server is in the middle of something, or its host so slow
/// that a collection takes minutes. Saved like that it would come back just as busy, and be given up
/// before it answers. It runs on, collection and all, and its caller tries again later. Any other failure
/// only leaves more to save, and is logged.
pub fn settle(
    id: &str,
    control: &mut Control,
    backend: propel_proto::api::BackendId,
    within: Duration,
) -> Result<()> {
    let stop: &dyn Fn() -> bool = &crate::boot::stop_requested;
    match control.call_unless::<PrepResult>(prep(backend), within, Some(stop)) {
        Ok(_) => Ok(()),
        Err(PropelError::Timeout { .. }) => Err(PropelError::ServerBusy {
            id: id.to_owned(),
            what: "finish its garbage collection".into(),
            after_ms: duration_ms(within),
        }),
        Err(e) if stop() => Err(e),
        Err(e) => {
            crate::logln!("propel-engine serve: {id}: prep: {e}");
            Ok(())
        }
    }
}

/// How long [`drop_caches`] may take.
const DROP_CACHES: Duration = Duration::from_secs(5);

/// Has the guest behind `control`, settled before, drop what saving its world has brought back into its
/// page cache. It only makes the snapshot smaller, so any failure but a stop is logged.
pub fn drop_caches(id: &str, control: &mut Control) -> Result<()> {
    let op = propel_proto::control::Op::Prep {
        gc: false,
        drop_caches: true,
        tidy: false,
    };
    let stop: &dyn Fn() -> bool = &crate::boot::stop_requested;
    match control.call_unless::<PrepResult>(op, DROP_CACHES, Some(stop)) {
        Err(e) if stop() => Err(e),
        Err(e) => {
            crate::logln!("propel-engine serve: {id}: dropping its page cache: {e}");
            Ok(())
        }
        Ok(_) => Ok(()),
    }
}

/// Where the log of the server behind `control` ends by now, which is where that of a server restored from
/// here begins. `None`: its guest didn't say so `within` that time, or not before a stop.
pub fn log_end(control: &mut Control, within: Duration) -> Option<u64> {
    let op = propel_proto::control::Op::Logs {
        from: u64::MAX,
        max_bytes: 1,
    };
    let stop: &dyn Fn() -> bool = &crate::boot::stop_requested;
    let end = control.call_unless::<propel_proto::control::LogsResult>(op, within, Some(stop));
    end.ok().map(|r| r.next)
}

/// `server_busy` of an instance whose server gave no answer to a status ping for `within`.
pub fn silent(id: &str, within: Duration) -> PropelError {
    PropelError::ServerBusy {
        id: id.to_owned(),
        what: "answer a status ping".into(),
        after_ms: duration_ms(within),
    }
}

/// How a VM ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Exited {
    /// The exit code, when it exited.
    pub code: Option<i32>,
    /// The signal, when one killed it (SIGKILL for every kill).
    pub signal: Option<i32>,
}

impl Exited {
    pub fn from_status(st: std::process::ExitStatus) -> Exited {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&st);
        #[cfg(not(unix))]
        let signal = None;
        Exited {
            code: st.code(),
            signal,
        }
    }
}

/// Readiness of a run-mode boot; both also need the server's `Done (` line, or what goes for it
/// ([`crate::boot::signs`]).
#[derive(Debug, Clone)]
pub enum Ready {
    /// A real Server List Ping on the slot's direct address.
    Slp,
    /// A log line (ANSI stripped) matching the regex.
    Log(regex::Regex),
}

/// Told something as it happens; the default tells nobody.
pub struct Hook<T>(Option<Arc<dyn Fn(T) + Send + Sync>>);

impl<T> Hook<T> {
    pub fn new(told: impl Fn(T) + Send + Sync + 'static) -> Hook<T> {
        Hook(Some(Arc::new(told)))
    }

    pub fn tell(&self, what: T) {
        if let Some(told) = &self.0 {
            told(what);
        }
    }
}

impl<T> Default for Hook<T> {
    fn default() -> Self {
        Hook(None)
    }
}

impl<T> Clone for Hook<T> {
    fn clone(&self) -> Self {
        Hook(self.0.clone())
    }
}

impl<T> std::fmt::Debug for Hook<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Hook({})", self.0.is_some())
    }
}

/// Told the pid of a VM's process (Firecracker, `runsc`) as soon as it exists, long before the VM is
/// ready: what its memory takes can be read from then on.
pub type Started = Hook<u32>;

/// What to boot.
#[derive(Debug, Clone)]
pub struct VmSpec {
    pub id: String,
    pub server_image: PathBuf,
    pub vcpus: u32,
    pub mem_mib: u32,
    /// Boot the kernel without `init_on_free=1`: much sooner up, but a `prep` would free nothing.
    /// For a VM that gets none.
    pub fast_boot: bool,
    /// The slot's egress (a bake always has `nat`).
    pub egress: LaunchEgress,
    /// Guest ports behind host ports `i = 1..` (run mode).
    pub extra_ports: Vec<u16>,
    pub ready: Ready,
    pub ready_timeout: Duration,
    /// Log lines (ANSI stripped) that end a boot before it is ready. Empty: none does.
    pub fail_on_log: regex::RegexSet,
    pub started: Started,
}

/// A snapshot to restore as a VM that the next snapshot is made of.
#[derive(Debug, Clone)]
pub struct CloneSpec {
    pub id: String,
    pub vmstate: PathBuf,
    pub memory: CloneMemory,
    /// As for any restore ([`crate::instance::drives`]).
    pub drives: Vec<crate::instance::Drive>,
    pub mem_mib: u32,
    pub egress: LaunchEgress,
    pub extra_ports: Vec<u16>,
    /// From its clock step to the server's first answer.
    pub ready_timeout: Duration,
    /// The server answers no status pings: its port has to take a connection instead.
    pub is_silent: bool,
    pub started: Started,
}

/// Where a [`CloneSpec`]'s memory is read from. What the VM writes is its own either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloneMemory {
    /// The snapshot's hot file, which is mapped.
    Hot(PathBuf),
    /// The directory of a snapshot whose disk tier is read as the VM needs it, page by page, into RAM
    /// that is all the VM's: it takes the room that a boot does.
    Chunks(PathBuf),
}

/// A ready VM.
#[derive(Debug, Clone)]
pub struct VmHandle {
    pub id: String,
    /// The instance directory: `v.sock` (control on 52, STEP on 53), logs.
    pub dir: PathBuf,
    pub pid: u32,
    pub slot: u16,
    pub direct: SocketAddr,
    /// The Paper log offset where readiness was reached.
    pub log_offset: u64,
    /// Fork → ready. Of a restored VM: until its server answered.
    pub boot_ms: f64,
    pub paper_done_secs: Option<f64>,
    pub slp: Option<SlpResult>,
}

impl VmHandle {
    pub fn vsock(&self) -> PathBuf {
        self.dir.join(propel_proto::guest::VSOCK_UDS)
    }
}

/// Where a snapshot is written: a fresh directory, on tmpfs or on the store's disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingDir {
    dir: PathBuf,
    on_disk: bool,
}

impl StagingDir {
    /// On tmpfs.
    pub fn new(dir: impl Into<PathBuf>) -> StagingDir {
        StagingDir {
            dir: dir.into(),
            on_disk: false,
        }
    }
    /// Beside hot tiers of `kind`, wherever those are.
    pub fn beside(kind: &crate::manifest::HotKind, dir: impl Into<PathBuf>) -> StagingDir {
        StagingDir {
            dir: dir.into(),
            on_disk: !kind.takes_ram(),
        }
    }
    /// On the store's disk: writing a snapshot there takes as long as the disk does.
    pub fn on_disk(dir: impl Into<PathBuf>) -> StagingDir {
        StagingDir {
            dir: dir.into(),
            on_disk: true,
        }
    }
    pub fn is_on_disk(&self) -> bool {
        self.on_disk
    }
    /// Where it is, as a snapshot's stats say it ([`crate::staging::STAT`]).
    pub fn place(&self) -> propel_proto::api::DumpStaging {
        if self.on_disk {
            propel_proto::api::DumpStaging::Disk
        } else {
            propel_proto::api::DumpStaging::Ram
        }
    }
    pub fn vmstate(&self) -> PathBuf {
        self.dir.join(crate::store::VMSTATE)
    }
    pub fn mem(&self) -> PathBuf {
        self.dir.join(crate::store::STAGING_MEM)
    }
    pub fn path(&self) -> &Path {
        &self.dir
    }
}

/// A full snapshot written by [`PausedVm::snapshot_and_kill`].
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotFiles {
    pub vmstate: PathBuf,
    pub mem: PathBuf,
    /// gVisor's `pages_meta.img`, kept beside the vmstate.
    pub pages_meta: Option<PathBuf>,
    /// The dump: `PUT /snapshot/create`, and to add `never_loaded` to it.
    pub create_ms: f64,
    /// How many bytes of the memory the VM never had: copied from the snapshot it was restored from.
    pub never_loaded: u64,
}

/// A running VM. There is no way back from [`RunningVm::pause`] except through a snapshot.
pub trait RunningVm: Send + std::fmt::Debug {
    fn handle(&self) -> &VmHandle;
    /// Pauses the vCPUs. Consumes the running VM.
    fn pause(self: Box<Self>) -> Result<Box<dyn PausedVm>>;
    /// SIGKILL and reap.
    fn kill(self: Box<Self>) -> Result<Exited>;
    /// Set once its memory can't be read any more: its guest answers nobody then.
    fn lost(&self) -> Arc<AtomicBool> {
        Arc::default()
    }
    /// Why that is so, while it hasn't ended. It explains whatever else fails from then on.
    fn memory_failure(&self) -> Option<PropelError> {
        None
    }
    /// What its server asked for first of its memory until it answered, for the next one of its snapshot to
    /// have that loaded ahead ([`crate::first`]).
    fn first(&self) -> Option<First> {
        None
    }
}

/// A paused VM. It has no resume.
pub trait PausedVm: Send + std::fmt::Debug {
    fn handle(&self) -> &VmHandle;
    /// How long the pause took.
    fn pause_ms(&self) -> f64;
    /// Consumes the VM: a Full `snapshot/create` into `dst`, then SIGKILL. The VM is killed even
    /// when the snapshot fails. `dumped` runs between the two, once the dump is complete (not
    /// when it failed): the last look at the VM's process, whose memory is exactly what was dumped.
    fn snapshot_and_kill(
        self: Box<Self>,
        dst: &StagingDir,
        dumped: &mut dyn FnMut(),
    ) -> Result<(SnapshotFiles, Exited)>;
    /// SIGKILL without a snapshot.
    fn kill(self: Box<Self>) -> Result<Exited>;
}

/// A bake boot's report.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BakeReport {
    pub boot_ms: f64,
    pub paper_done_secs: Option<f64>,
    /// Paper's exit code: 0 when Propel's `stop` ended it; anything else fails the build.
    pub paper_exit_code: i32,
    /// The serial console's tail, for a failure report.
    pub log_tail: Vec<String>,
    /// The tail of the server's own log, for the same; empty where Propel ended it.
    pub server_log: Vec<String>,
}

/// Boots VMs: Firecracker microVMs, or gVisor sandboxes.
pub trait Hypervisor {
    /// What it runs. A gVisor snapshot skips the guest's prep (its memory is copied out by
    /// page, with no balloon or page cache of its own to drop).
    fn backend(&self) -> propel_proto::api::BackendId {
        MICROVMS
    }
    /// A run-mode boot, returned once ready (`Done (` + `spec.ready`). `note` hears, as it happens, what
    /// makes it take longer than it should ([`crate::backing::Shortage::line`]).
    fn boot(&self, spec: &VmSpec, note: &mut dyn FnMut(String)) -> Result<Box<dyn RunningVm>>;
    /// Restores a snapshot, returned once its server answers. It has the host's time then and random
    /// numbers of its own, and nobody told it who it is.
    fn restore(&self, spec: &CloneSpec) -> Result<Box<dyn RunningVm>>;
    /// A bake-mode boot: ready at `Done (` (or what goes for it: [`crate::boot::signs`]), then `during` (the build's work against the running
    /// server, such as a pre-join), then a clean `shutdown` and power-off. A `during` that fails
    /// kills the VM and fails the bake. The image is left for the caller to fsck. `note`: as for a boot.
    fn bake(
        &self,
        spec: &VmSpec,
        note: &mut dyn FnMut(String),
        during: &mut dyn FnMut(&VmHandle) -> Result<()>,
    ) -> Result<BakeReport>;
    /// Whether the kernel ended one of its VMs, which are all gone by now, for want of memory
    /// ([`crate::oom::Noted`]). Whatever failed with it did because of that.
    fn out_of_memory(&self) -> bool {
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    /// `f` with a guest that answers its one request with `reply` (nothing: never).
    fn asked(reply: &'static str, f: impl FnOnce(&mut Control) -> Result<()>) -> Result<()> {
        let (host, guest) = UnixStream::pair().unwrap();
        let answers = std::thread::spawn(move || {
            let mut asked = String::new();
            BufReader::new(&guest).read_line(&mut asked).unwrap();
            assert!(asked.contains("prep"), "{asked}");
            (&guest).write_all(reply.as_bytes()).unwrap();
            guest
        });
        let mut c = Control::on(host).unwrap();
        let r = f(&mut c);
        drop(answers.join().unwrap());
        r
    }

    fn settled(reply: &'static str, within: Duration) -> Result<()> {
        asked(reply, |c| settle("ins_1", c, MICROVMS, within))
    }

    #[test]
    fn a_page_cache_that_stays_refuses_nothing() {
        const FAILED: &str =
            "{\"id\":1,\"ok\":false,\"error\":{\"code\":\"timeout\",\"message\":\"a slow disk\"}}\n";
        asked(FAILED, |c| drop_caches("ins_1", c)).unwrap();
        let stop = Arc::new(AtomicBool::new(true));
        let r = crate::boot::with_cancel(stop, || asked("", |c| drop_caches("ins_1", c)));
        assert!(r.unwrap_err().to_string().contains("stopped (cancelled) during"));
    }

    #[test]
    fn only_a_server_that_isnt_done_in_time_is_busy() {
        let s = Duration::from_secs(10);
        settled(
            "{\"id\":1,\"ok\":true,\"result\":{\"gc_ms\":300,\"drop_ms\":9}}\n",
            s,
        )
        .unwrap();
        // It costs a larger snapshot, no more.
        settled(
            "{\"id\":1,\"ok\":false,\"error\":{\"code\":\"internal\",\"message\":\"jcmd exited 1\"}}\n",
            s,
        )
        .unwrap();
        // The guest's own limit, and the host's.
        let guests = settled(
            "{\"id\":1,\"ok\":false,\"error\":{\"code\":\"timeout\",\"message\":\"no exit after 120000 ms\"}}\n",
            s,
        );
        let hosts = settled("", Duration::from_millis(50));
        for (e, after_ms) in [(guests, 10_000), (hosts, 50)] {
            let want = PropelError::ServerBusy {
                id: "ins_1".into(),
                what: "finish its garbage collection".into(),
                after_ms,
            };
            assert_eq!(e.unwrap_err(), want);
        }
    }

    #[test]
    fn a_stop_ends_the_wait() {
        let stop = Arc::new(AtomicBool::new(false));
        let t = Instant::now();
        let r = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                stop.store(true, Ordering::SeqCst);
            });
            crate::boot::with_cancel(stop.clone(), || settled("", Duration::from_secs(60)))
        });
        assert!(r.unwrap_err().to_string().contains("stopped (cancelled) during"));
        assert!(t.elapsed() < Duration::from_secs(10));
    }
}
