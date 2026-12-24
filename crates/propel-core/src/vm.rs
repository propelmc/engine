//! The VM typestate (spec §3.1): **pause → snapshot → kill, never resume in place**.
//!
//! An in-place resume let guest clocks jump and tripped Paper's watchdog, Hikari and CoreProtect
//! ([H] finding 2), so the type system rules it out: a [`RunningVm`] can only be paused or killed,
//! and a [`PausedVm`] can only be snapshotted-and-killed or killed. Both consume the VM (`self:
//! Box<Self>`), so nothing can touch it afterwards, and no method — on either trait or anywhere
//! in the Firecracker client — moves a paused VM back to running. `tests/typestate.rs` proves it
//! with `trybuild` compile-fail cases; a source grep keeps Firecracker's in-place resume state
//! string out of the codebase.

use crate::Result;
use crate::mc::slp::SlpResult;
use propel_proto::guest::LaunchEgress;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

/// Readiness of a run-mode boot; both also require Paper's `Done (` line.
#[derive(Debug, Clone)]
pub enum Ready {
    /// A real Server List Ping on the slot's direct address.
    Slp,
    /// A Paper log line (ANSI stripped) matching the regex.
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
    /// Fork → ready.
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
    /// `PUT /snapshot/create`.
    pub create_ms: f64,
}

/// A running VM. There is no way back from [`RunningVm::pause`] except through a snapshot.
pub trait RunningVm: Send + std::fmt::Debug {
    fn handle(&self) -> &VmHandle;
    /// Pauses the vCPUs. Consumes the running VM.
    fn pause(self: Box<Self>) -> Result<Box<dyn PausedVm>>;
    /// SIGKILL and reap.
    fn kill(self: Box<Self>) -> Result<Exited>;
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
}

/// Boots VMs: Firecracker microVMs, or gVisor sandboxes.
pub trait Hypervisor {
    /// What it runs. A gVisor snapshot skips the guest's prep (its memory is copied out by
    /// page, with no balloon or page cache of its own to drop).
    fn backend(&self) -> propel_proto::api::BackendId {
        MICROVMS
    }
    /// A run-mode boot, returned once ready (`Done (` + `spec.ready`).
    fn boot(&self, spec: &VmSpec) -> Result<Box<dyn RunningVm>>;
    /// A bake-mode boot: ready at `Done (`, then `during` (the build's work against the running
    /// server, such as a pre-join), then a clean `shutdown` and power-off. A `during` that fails
    /// kills the VM and fails the bake. The image is left for the caller to fsck.
    fn bake(&self, spec: &VmSpec, during: &mut dyn FnMut(&VmHandle) -> Result<()>) -> Result<BakeReport>;
}
