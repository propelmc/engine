//! A VM on Linux (root): Firecracker with KVM, or a gVisor sandbox (`runsc`). `fc-spawner` starts
//! either one in the instance directory; Firecracker then takes its orders over its API socket.

use super::{API_TIMEOUT, LOAD_TIMEOUT, Place, Started, fresh_logs, restore_failure, snapshot_timeout};
use crate::behind::{Running, renice};
use crate::boot::{boot_failure, ms, stop_checkpoint, stop_requested};
use crate::fc::api::{FcApi, FcError};
use crate::fc::cgroup::{self, IdleCgroup, InstanceCgroup};
use crate::fc::config::{self, BootConfig};
use crate::fc::spawner::{SpawnSpec as Fork, Spawner};
use crate::first::First;
use crate::gvisor::host::Sandbox;
use crate::gvisor::{GvisorBoot, SandboxSpec};
use crate::instance::{
    GvisorRestore, ID_PREFIX, Reservation, SpawnSpec, anon_bytes, hugetlb_anon_pages, load_body,
    sandbox_bytes, sandbox_cgroup,
};
use crate::net::groups::Program;
use crate::net::slots::Slot;
use crate::oom::Who;
use crate::pagesource::{ChunkSource, MappedFile, PageSource};
use crate::snapshots::hot::Mapped;
use crate::thp::{Boot, Pages};
use crate::uffd::linux::UffdServer;
use crate::uffd::unloaded::Unloaded;
use crate::vm::{SnapshotFiles, StagingDir};
use crate::{PropelError, Result};
use propel_proto::api::{MemoryBacking, UffdStats};
use propel_proto::vsock::CONTROL_PORT;
use std::fs::File;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const CGROUP_DESTROY_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a restoring sandbox's control port is tried.
const GVISOR_CONTROL_RETRY: Duration = Duration::from_millis(2);

/// Whether `pid` is running (not gone, not a zombie).
fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, rest)| !rest.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

/// A VM and what is its own. Dropped, it is killed and reaped, then what serves its memory goes (nothing
/// faults any more), its sandbox's host side, its cgroup, and the spawner thread last: a VM dies
/// with the thread that forked it.
#[derive(Debug)]
pub struct Vm {
    pid: u32,
    dir: PathBuf,
    slot: Slot,
    child: Option<Child>,
    /// What makes a booted guest's memory huge pages.
    memory: Option<Pages>,
    uffd: Option<UffdServer>,
    /// The hot file that Firecracker maps, if it does.
    hot: Option<Mapped>,
    /// A gVisor sandbox's host side (its netns, state, image dir).
    sandbox: Option<Sandbox>,
    cgroup: Option<InstanceCgroup>,
    /// The one around it that is idle, if it gives way to others ([`Place::behind`]).
    idle: Option<IdleCgroup>,
    spawner: Option<Spawner>,
    oom: Who,
}

/// Says whether the kernel of the guest behind the vsock at `uds` is up: its init listens then.
fn kernel_is_up(uds: PathBuf) -> impl Fn() -> bool {
    move || crate::vsock::connect(&uds, CONTROL_PORT, Duration::ZERO).is_ok()
}

/// Whether the dump of a VM that is `who` to the kernel may be slowed down ([`Vm::as_fast_as_the_disk`]).
/// Not of a server in 2 MiB pages: they aren't counted in its cgroup, and the kernel slows down by how far
/// one is past its limit in proportion to that. Next to nothing being in there, it all but stops.
fn may_be_slowed(who: Who) -> bool {
    who != Who::PooledServer
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.stop();
        self.memory.take();
        self.uffd.take();
        self.sandbox.take();
        if let Some(cg) = self.cgroup.take() {
            let _ = cg.destroy(CGROUP_DESTROY_TIMEOUT);
        }
        self.spawner.take();
    }
}

impl Vm {
    /// Its logs and its cgroup, which is optional (§3.2): without a writable cgroup2 hierarchy the
    /// VM runs without one ([`Vm::cgroup`]).
    fn new(p: &Place<'_>) -> Result<(Vm, File)> {
        let (_, serial) = fresh_logs(p.dir)?;
        let root = Path::new(cgroup::CGROUP_ROOT);
        let (idle, own) = p
            .behind
            .filter(|_| p.cgroup)
            .and_then(|_| {
                let made = cgroup::behind(root, p.id);
                made.inspect_err(|e| {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    // Its starter's nice value alone says it then.
                    ONCE.call_once(|| {
                        crate::logln!("propel-engine serve: bases are made at nice 19 (no idle cgroup: {e})");
                    });
                })
                .ok()
            })
            .unzip();
        let usual = || InstanceCgroup::create(root, p.id).ok();
        let cgroup = own.or_else(|| p.cgroup.then(usual).flatten());
        let vm = Vm {
            pid: 0,
            dir: p.dir.to_path_buf(),
            slot: *p.slot,
            child: None,
            memory: None,
            uffd: None,
            hot: None,
            sandbox: None,
            cgroup,
            idle,
            spawner: None,
            oom: Who::of_vm(p.id),
        };
        Ok((vm, serial))
    }

    /// Starts `exe` and tells `started` its pid.
    fn fork(
        &mut self,
        exe: &Path,
        args: Vec<String>,
        netns: Option<PathBuf>,
        serial: File,
        started: &mut dyn FnMut(u32),
    ) -> Result<()> {
        let spawner = Spawner::start().map_err(|e| PropelError::Internal(format!("fc-spawner: {e}")))?;
        let child = spawner
            .spawn(Fork {
                exe: exe.to_path_buf(),
                args,
                cwd: self.dir.clone(),
                netns,
                cgroup: self.cgroup(),
                output: Some(serial),
                oom: self.oom,
            })
            .map_err(|e| PropelError::Internal(format!("spawn {}: {e}", self.name())))?;
        self.pid = child.id();
        self.spawner = Some(spawner);
        self.child = Some(child);
        started(self.pid);
        Ok(())
    }

    /// Starts Firecracker and waits until it takes orders, which it says it doesn't (`Err`'s
    /// message) once it is gone or a stop was requested.
    fn firecracker(
        &mut self,
        p: &Place<'_>,
        serial: File,
        started: &mut dyn FnMut(u32),
    ) -> Result<std::result::Result<Duration, String>> {
        self.fork(
            p.program,
            config::args(),
            Some(p.slot.netns_path()),
            serial,
            started,
        )?;
        if let Some(b) = p.behind {
            let process = Process::of(self.pid, self.idle.clone());
            let process = process.map_err(|e| PropelError::Internal(format!("pidfd_open: {e}")))?;
            b.runs(Arc::new(process));
        }
        Ok(self
            .api(API_TIMEOUT)
            .wait_listening(API_TIMEOUT, || self.running() && !stop_requested()))
    }

    fn api(&self, timeout: Duration) -> FcApi {
        FcApi::new(&self.dir.join(config::API_SOCK), timeout)
    }

    /// Boots `cfg`, in a gVisor sandbox instead of a Firecracker VM with `gvisor`; its guest is
    /// up once it answers. `started` hears its pid.
    pub fn boot(
        p: &Place<'_>,
        cfg: &BootConfig,
        gvisor: Option<&GvisorBoot>,
        started: &mut dyn FnMut(u32),
    ) -> Result<(Vm, Started)> {
        let (mut vm, serial) = Vm::new(p)?;
        if let Some(g) = gvisor {
            // `runsc run` in the foreground: the sandbox is up once its guest answers.
            let sb = SandboxSpec {
                cgroup: vm.cgroup(),
                ..g.sandbox(p, cfg)
            };
            vm.sandbox = Some(Sandbox::prepare(&g.runsc, &sb, p.slot)?);
            let at = Instant::now();
            vm.fork(&g.runsc, sb.run_args(), None, serial, started)?;
            return Ok((
                vm,
                Started {
                    spawn: Duration::ZERO,
                    configure: Duration::ZERO,
                    run: Duration::ZERO,
                    at,
                    shortage: None,
                },
            ));
        }
        let spawn = vm.firecracker(p, serial, started)?.map_err(|m| {
            // A stop, or a VM that died, explains the wait's end better than the wait itself.
            vm.check("before the boot", &[])
                .err()
                .unwrap_or_else(|| boot_failure(vm.why(m), p.dir, &[]))
        })?;
        let api = vm.api(API_TIMEOUT);
        let put = |vm: &Vm, api: &FcApi, c: &config::Call| {
            api.put_unless(c.path, &c.body, &stop_requested).map_err(|e| {
                let stopped = stop_checkpoint("during the boot").err();
                stopped.unwrap_or_else(|| boot_failure(vm.why(format!("{}: {e}", c.path)), p.dir, &[]))
            })
        };
        let memory = u64::from(cfg.mem_mib) << 20;
        let boot = Boot::of(
            cfg.fast_boot,
            memory,
            crate::backing::small_pages_slow(crate::probe::env()),
            crate::thp::scarce(memory),
        );
        let calls = BootConfig {
            fast_boot: boot.fast,
            ..cfg.clone()
        }
        .calls();
        let (start, configure) = calls.split_last().expect("calls end with InstanceStart");
        let t = Instant::now();
        configure.iter().try_for_each(|c| put(&vm, &api, c))?;
        let configure = t.elapsed();
        let up = kernel_is_up(p.dir.join(config::VSOCK_UDS));
        vm.memory = Some(Pages::of_boot(p.id, vm.pid, memory, boot.worth, up));
        let api = vm.api(boot.answers_within);
        let at = Instant::now();
        put(&vm, &api, start)?;
        let run = at.elapsed();
        let shortage = vm.memory.as_ref().and_then(Pages::shortage);
        Ok((
            vm,
            Started {
                spawn,
                configure,
                run,
                at,
                shortage,
            },
        ))
    }

    /// Restores `spec`, up to the point where its guest runs again. `started` hears its pid.
    pub fn restore(p: &Place<'_>, spec: &SpawnSpec, started: &mut dyn FnMut(u32)) -> Result<(Vm, Started)> {
        let (mut vm, serial) = Vm::new(p)?;
        if let Some(g) = &spec.gvisor {
            return vm.restore_gvisor(p, spec, g, serial, started);
        }
        if spec.memory_backing == MemoryBacking::Hugetlb2m {
            vm.oom = Who::PooledServer;
        }
        if spec.memory_backing == MemoryBacking::File4k {
            vm.hot = Mapped::open(&spec.hot).ok();
        }
        if spec.memory_backing == MemoryBacking::Uffd4k {
            // A durable wake pages its memory straight out of the disk tier's chunks: nothing of an
            // asleep instance stays in RAM.
            // A lazy remote restore's source was opened before the fork (`spec.pages`).
            let mut first = None;
            let source: Arc<dyn PageSource> = match (&spec.pages, &spec.chunks) {
                (Some(p), _) => {
                    first = Some(p.first.clone());
                    p.source.clone()
                }
                (None, Some(chunks)) => {
                    let source = ChunkSource::open(chunks)?;
                    first = Some(First::read(chunks, source.block_size()));
                    Arc::new(source)
                }
                (None, None) => {
                    let hot = MappedFile::open(&spec.hot)?;
                    Arc::new(match spec.huge_blocks {
                        true => {
                            let hot = hot.in_blocks_of(crate::uffd::HUGE).for_a_start();
                            // The list is beside the snapshot's other files.
                            let dir = crate::fsx::parent_dir(&spec.vmstate);
                            first = Some(First::read(dir, hot.block_size()));
                            hot
                        }
                        false => hot,
                    })
                }
            };
            vm.uffd = Some(UffdServer::start(
                &p.dir.join(crate::uffd::SOCKET),
                source,
                first,
                API_TIMEOUT + LOAD_TIMEOUT,
            )?);
        }
        let spawn = vm.firecracker(p, serial, started)?.map_err(|m| {
            vm.check_restoring("before the snapshot load")
                .err()
                .unwrap_or_else(|| restore_failure(vm.why(m), p.dir))
        })?;
        let at = Instant::now();
        vm.api(LOAD_TIMEOUT)
            .put_unless(
                "/snapshot/load",
                &load_body(&spec.vmstate, spec.memory_backing, &spec.hot),
                &|| vm.failed().is_some(),
            )
            // Firecracker touches guest memory while it loads (device state): a remote chunk that
            // couldn't be fetched ends the load, and is the reason. So is what Firecracker itself says is
            // wrong: it exits right after.
            .map_err(|e| {
                let refused = matches!(e, FcError::Status { .. });
                let ended = || vm.check_restoring("during the snapshot load").err();
                vm.cause()
                    .or_else(|| if refused { None } else { ended() })
                    .unwrap_or_else(|| restore_failure(vm.why(e.to_string()), p.dir))
            })?;
        let run = at.elapsed();
        vm.check_restoring("during the snapshot load")?;
        Ok((
            vm,
            Started {
                spawn,
                configure: Duration::ZERO,
                run,
                at,
                shortage: None,
            },
        ))
    }

    /// [`Vm::restore`] on gVisor: the sandbox netns rebuilt, the restore's image dir (hard links
    /// into the hot tier), then `runsc restore --background=false` in the foreground; it is
    /// restored once its guest's control port answers (every page is loaded by then).
    fn restore_gvisor(
        mut self,
        p: &Place<'_>,
        spec: &SpawnSpec,
        g: &GvisorRestore,
        serial: File,
        started: &mut dyn FnMut(u32),
    ) -> Result<(Vm, Started)> {
        let sb = SandboxSpec {
            id: p.id.to_owned(),
            dir: p.dir.to_path_buf(),
            root: g.root.clone(),
            server_bind: None,
            mode: propel_proto::guest::GuestMode::Run,
            vcpus: g.vcpus,
            mem_mib: spec.mem_mib,
            run_mib: g.run_mib,
            tmp_mib: g.tmp_mib,
            slot: p.slot.n,
            cgroup: self.cgroup(),
        };
        let mut sandbox = Sandbox::prepare(&g.runsc, &sb, p.slot)?;
        sandbox.image = Some(g.image_dir.clone());
        self.sandbox = Some(sandbox);
        crate::gvisor::host::restore_image(&g.image_dir, &spec.vmstate, &g.pages_meta, &spec.hot)?;
        let at = Instant::now();
        self.fork(&g.runsc, sb.restore_args(&g.image_dir), None, serial, started)?;
        let up = crate::vsock::connect_with(
            &p.dir.join(config::VSOCK_UDS),
            CONTROL_PORT,
            API_TIMEOUT + LOAD_TIMEOUT,
            GVISOR_CONTROL_RETRY,
            || self.check_restoring("during the restore"),
        )
        .map_err(|e| match e {
            PropelError::Timeout { .. } => {
                restore_failure(format!("the restored guest never answered: {e}"), p.dir)
            }
            other => other,
        })?;
        drop(up);
        Ok((self, Started::at_once(at)))
    }

    /// Its program's name, for messages.
    pub fn name(&self) -> &'static str {
        match self.sandbox {
            Some(_) => "runsc",
            None => "firecracker",
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Where the host reaches the guest's `port`, past the forwarder.
    pub fn direct(&self, port: u16) -> SocketAddr {
        self.slot.direct(port).into()
    }

    /// None: its slot has a network namespace, and its network group's rules are for that.
    pub fn network(&self) -> Option<Arc<dyn Program>> {
        None
    }

    pub fn cgroup(&self) -> Option<PathBuf> {
        self.cgroup.as_ref().map(|c| c.path.clone())
    }

    pub fn running(&self) -> bool {
        running(self.pid)
    }

    /// Whether the kernel ended it because the machine was out of memory.
    pub fn out_of_memory(&self) -> bool {
        self.cgroup.as_ref().is_some_and(InstanceCgroup::out_of_memory)
    }

    /// `None` while it runs, else how it ended.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        self.child.as_mut()?.try_wait().ok().flatten()
    }

    /// Why its memory can't be served any more, if so.
    pub fn failed(&self) -> Option<String> {
        self.uffd.as_ref()?.failed()
    }

    /// The page source's `remote_fetch_failed` behind that, which is that whatever else came of it: it names
    /// the chunk, and only the store's state decides whether trying again helps.
    pub fn cause(&self) -> Option<PropelError> {
        self.uffd
            .as_ref()?
            .cause()
            .filter(|e| e.code() == propel_proto::ErrorCode::RemoteFetchFailed)
    }

    /// Set once its memory can't be served any more ([`Vm::failed`]): its guest answers nobody then.
    pub fn lost(&self) -> Arc<AtomicBool> {
        self.uffd.as_ref().map(UffdServer::lost).unwrap_or_default()
    }

    /// Makes `call`, a request that Firecracker may need the guest's memory for. It has to give up once that
    /// can't be served any more, as the answer may never come then. That is the error, whatever `call` returns:
    /// a dump may lack pages.
    fn while_served(&self, call: impl FnOnce(&dyn Fn() -> bool) -> Result<()>) -> Result<()> {
        let done = call(&|| self.failed().is_some());
        self.memory_failure()
            .map_or(done, Err)
            .map_err(|e| self.explain(e))
    }

    /// `e`, which came of the VM's end where the kernel ended it for want of memory: then that is the error.
    fn explain(&self, e: PropelError) -> PropelError {
        match self.out_of_memory() {
            true => self.crashed(String::new()),
            false => e,
        }
    }

    /// Its server answers, and stays: what it asked for until now is what it asks for first ([`Vm::first`]), and
    /// what its boot missed of large pages is made up for.
    pub fn settle(&self) {
        if let Some(m) = &self.memory {
            m.settle();
        }
        if let Some(u) = &self.uffd {
            u.settle();
        }
    }

    /// Whether what it hasn't got of its memory yet comes over a network.
    pub fn loads_over_network(&self) -> bool {
        self.uffd.as_ref().is_some_and(UffdServer::over_network)
    }

    /// What it asked for first of its memory, for its next wake to load ahead, or for the next server of its
    /// snapshot. `None`: it doesn't answer yet, or its memory isn't served in 2 MiB blocks.
    pub fn first(&self) -> Option<First> {
        self.uffd.as_ref()?.first()
    }

    /// How many of its page faults were served from its snapshot so far, and how many chunks before
    /// any. `None`: nothing serves them but the kernel.
    pub fn served(&self) -> Option<(u64, u64)> {
        self.uffd.as_ref().map(UffdServer::served)
    }

    /// Where its memory came from so far; `login`: when its first player joined.
    pub fn stats(&self, login: Option<Instant>) -> Option<UffdStats> {
        self.uffd.as_ref().map(|u| u.stats(login))
    }

    /// Stops its CPUs, for good.
    pub fn pause(&self) -> Result<()> {
        // They would only be in the way of the dump that comes next.
        self.memory.as_ref().inspect(|m| m.end());
        self.uffd.as_ref().inspect(|u| u.saving());
        match &self.sandbox {
            Some(sb) => sb.pause(),
            None => self.while_served(|lost| {
                let paused = self.api(API_TIMEOUT).pause_unless(lost);
                paused.map_err(PropelError::internal)
            }),
        }
    }

    /// Writes the paused VM's full snapshot into `dst`: Firecracker's `snapshot/create`, or
    /// `runsc checkpoint` (`checkpoint.img` as the vmstate, `pages.img` as the memory). The memory may lack
    /// what it never had ([`Vm::unloaded`]).
    pub fn snapshot(&self, dst: &StagingDir, mem_mib: u32) -> Result<SnapshotFiles> {
        let t = Instant::now();
        let timeout = snapshot_timeout(mem_mib, dst.is_on_disk());
        if let Some(sb) = &self.sandbox {
            // Like Firecracker's snapshot/create: the whole memory is written.
            self.as_fast_as_the_disk(dst, || sb.checkpoint(dst.path(), timeout))?;
            let (vmstate, mem, meta) = crate::gvisor::host::checkpoint_files(dst.path());
            return Ok(SnapshotFiles {
                vmstate,
                mem,
                pages_meta: Some(meta),
                create_ms: ms(t.elapsed()),
                never_loaded: 0,
            });
        }
        // It reads the whole memory, what the guest never asked for too.
        self.uffd.as_ref().inspect(|u| u.dumping(&dst.vmstate()));
        let dump = || {
            self.while_served(|lost| {
                // A dump to disk takes long enough that a kill or the daemon's shutdown must not wait for it.
                let stop = || lost() || dst.is_on_disk() && stop_requested();
                self.api(timeout)
                    .put_unless("/snapshot/create", &config::snapshot_body(dst), &stop)
                    .map_err(PropelError::internal)
            })
        };
        self.as_fast_as_the_disk(dst, || match &self.hot {
            Some(hot) => hot.keeping_holes(dump),
            None => dump(),
        })?;
        Ok(SnapshotFiles {
            vmstate: dst.vmstate(),
            mem: dst.mem(),
            pages_meta: None,
            create_ms: ms(t.elapsed()),
            never_loaded: 0,
        })
    }

    /// What its dump has as zeros although it isn't: its snapshot's, as it was never loaded. It is to be
    /// copied there, best once the VM is gone.
    pub fn unloaded(&self) -> Option<Unloaded> {
        self.uffd.as_ref().map(UffdServer::unloaded)
    }

    /// Runs `dump` to `dst`, slowed down to the disk while [`crate::room::dump_may_take`] says so.
    fn as_fast_as_the_disk<T>(&self, dst: &StagingDir, dump: impl FnOnce() -> T) -> T {
        let may_take = || crate::room::dump_may_take(crate::instance::available()?);
        match &self.cgroup {
            Some(cg) if dst.is_on_disk() && may_be_slowed(self.oom) => cg.slowed(&may_take, dump),
            _ => dump(),
        }
    }

    /// SIGKILLs and reaps it; how it ended (`None`: it already was).
    pub fn stop(&mut self) -> Option<ExitStatus> {
        let mut c = self.child.take()?;
        let _ = c.kill();
        c.wait().ok()
    }
}

/// A Firecracker that is somebody else's, who may have reaped it.
#[derive(Debug)]
struct Process {
    pid: u32,
    pidfd: OwnedFd,
    idle: Option<IdleCgroup>,
}

impl Process {
    /// `pid` is a child that isn't reaped yet.
    fn of(pid: u32, idle: Option<IdleCgroup>) -> std::io::Result<Process> {
        // SAFETY: pidfd_open takes a pid and flags, and returns an fd that is this value's.
        let pidfd = unsafe {
            let fd = libc::syscall(libc::SYS_pidfd_open, pid.cast_signed(), 0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(RawFd::try_from(fd).map_err(std::io::Error::other)?)
        };
        Ok(Process { pid, pidfd, idle })
    }

    /// Sends it `signal` (0: none). Whether it is there.
    fn signal(&self, signal: i32) -> bool {
        // SAFETY: an open pidfd, and no information to go with the signal.
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        r == 0
    }
}

impl Running for Process {
    fn end(&self) {
        self.signal(libc::SIGKILL);
    }

    fn hurry(&self) {
        if !self.signal(0) {
            return;
        }
        // Its threads count among themselves in a cgroup of their own, and among others without one.
        let threads = std::fs::read_dir(format!("/proc/{}/task", self.pid));
        for t in threads.into_iter().flatten().flatten() {
            if let Some(id) = t.file_name().to_str().and_then(|n| n.parse().ok()) {
                renice(id);
            }
        }
        if let Some(cg) = &self.idle
            && let Err(e) = cg.set_idle(false)
        {
            crate::logln!("propel-engine serve: {}: cpu.idle: {e}", cg.path.display());
        }
    }
}

// ---- what a previous daemon left --------------------------------------------------------------

/// The process names an instance's VMM runs as: Firecracker, or the foreground `runsc` whose
/// sandbox and gofer die with it (PDEATHSIG).
const VMM_COMMS: [&str; 2] = ["firecracker", "runsc"];

fn is_vmm(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| VMM_COMMS.contains(&c.trim()))
}

/// Whether `pid` is a Firecracker (or `runsc`) running in `dir` (its cwd), not a recycled pid —
/// possibly another instance's.
fn is_firecracker_of(pid: u32, dir: &Path) -> bool {
    running(pid) && is_vmm(pid) && std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == dir)
}

/// Every process named `firecracker` (or `runsc`) whose cwd is under `root` (reconcile: a
/// previous daemon's VMs or sandboxes that outlived it, their cgroup gone or never made).
fn stray_firecrackers(root: &Path) -> Vec<u32> {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| {
            is_vmm(pid)
                && std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd.starts_with(root))
        })
        .collect()
}

/// The program that runs this daemon's VMs, of `program`: that itself.
pub fn settle(program: &Path, _: &Path) -> Result<PathBuf> {
    Ok(program.to_path_buf())
}

/// Whether anything a previous daemon ran still does: in a VM's cgroup, or in a directory
/// under `instances`.
pub fn any_left(instances: &Path) -> bool {
    let mut cgroups = cgroup::leftovers(Path::new(cgroup::CGROUP_ROOT)).into_iter();
    cgroups.any(|c| !c.procs().is_empty()) || !stray_firecrackers(instances).is_empty()
}

/// Kills whatever runs in a VM's cgroup, one whose directory is already gone included; how
/// many processes that were.
pub fn end_known() -> u32 {
    cgroup::leftovers(Path::new(cgroup::CGROUP_ROOT))
        .iter()
        .map(end_cgroup)
        .sum()
}

fn end_cgroup(c: &InstanceCgroup) -> u32 {
    let n = u32::try_from(c.procs().len()).unwrap_or(u32::MAX);
    let _ = c.destroy(CGROUP_DESTROY_TIMEOUT);
    n
}

/// Kills every VM running in a directory under `instances`; how many that were.
pub fn end_strays(instances: &Path) -> u32 {
    stray_firecrackers(instances).into_iter().map(end_pid).sum()
}

fn end_pid(pid: u32) -> u32 {
    // SAFETY: SIGKILL to a Firecracker (or `runsc`) running in an instance directory.
    unsafe { libc::kill(pid.cast_signed(), libc::SIGKILL) };
    1
}

/// Kills what instance dir `dir`, whose owner died, still runs (PDEATHSIG normally got it): `pid`,
/// if that is still its VM, and its cgroup. How many processes that were.
pub fn end_of(dir: &Path, pid: Option<u32>) -> u32 {
    let own = pid.filter(|&p| is_firecracker_of(p, dir)).map_or(0, end_pid);
    let id = dir.file_name().and_then(|n| n.to_str());
    let cg = id
        .filter(|n| n.starts_with(ID_PREFIX))
        .map(|id| InstanceCgroup::of(Path::new(cgroup::CGROUP_ROOT), id))
        .filter(|cg| cg.path.is_dir());
    own + cg.map_or(0, |c| end_cgroup(&c))
}

// ---- memory -----------------------------------------------------------------------------------

/// What a live instance's Firecracker has consumed of its reservation so far: copy-on-write
/// hugepages, or anonymous bytes (a sandbox's: its own cgroup's anon and shmem). 0 when unknown (no
/// pid yet, or `/proc` unreadable), which only ever over-reserves.
pub fn consumed(r: &Reservation) -> u64 {
    match *r {
        Reservation::Hugepages { fc_pid: Some(p), .. } => {
            std::fs::read_to_string(format!("/proc/{p}/numa_maps"))
                .map(|s| hugetlb_anon_pages(&s))
                .unwrap_or(0)
        }
        Reservation::Ram { fc_pid: Some(p), .. } | Reservation::Server { fc_pid: Some(p), .. } => {
            std::fs::read_to_string(format!("/proc/{p}/status"))
                .map(|s| anon_bytes(&s))
                .unwrap_or(0)
        }
        Reservation::Sandbox { pid: Some(p), .. } => std::fs::read_to_string(format!("/proc/{p}/cgroup"))
            .ok()
            .and_then(|c| {
                let cg = sandbox_cgroup(&c)?;
                std::fs::read_to_string(Path::new(cgroup::CGROUP_ROOT).join(cg).join("memory.stat")).ok()
            })
            .map_or(0, |s| sandbox_bytes(&s)),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_tells_live_from_gone_and_zombie() {
        assert!(running(std::process::id()));
        assert!(!running(u32::MAX));
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        // Unreaped: a zombie once it exits.
        let t = Instant::now();
        while running(pid) {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        c.wait().unwrap();
        assert!(!running(pid));
    }

    /// A child that sleeps, behind everything else.
    fn asleep() -> std::process::Child {
        let mut c = std::process::Command::new("nice");
        c.args(["-n", "19", "sleep", "60"]).spawn().unwrap()
    }

    fn nice(pid: u32) -> i32 {
        // SAFETY: it reads that of a child that isn't reaped.
        unsafe { libc::getpriority(libc::PRIO_PROCESS, pid) }
    }

    #[test]
    fn a_vm_in_the_background_ends_or_goes_on_like_any_other() {
        let d = tempfile::tempdir().unwrap();
        for file in ["cgroup.controllers", "cgroup.subtree_control"] {
            std::fs::write(d.path().join(file), "cpu").unwrap();
        }
        std::fs::create_dir(d.path().join("propel-bases")).unwrap();
        std::fs::write(d.path().join("propel-bases/cpu.idle"), "0").unwrap();
        let (idle, _own) = cgroup::behind(d.path(), "ins_a").unwrap();
        let cpu_idle = || std::fs::read_to_string(idle.path.join("cpu.idle")).unwrap();
        assert_eq!(cpu_idle(), "1");
        let mut c = asleep();
        let t = Instant::now();
        while nice(c.id()) != 19 {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        let p = Process::of(c.id(), Some(idle.clone())).unwrap();
        p.hurry();
        assert_eq!(cpu_idle(), "0");
        // SAFETY: no preconditions.
        let is_root = unsafe { libc::geteuid() } == 0;
        assert_eq!(nice(c.id()), if is_root { 0 } else { 19 });
        p.end();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&c.wait().unwrap()),
            Some(9)
        );

        // It is gone, and its number may be another's: neither does anything.
        idle.set_idle(true).unwrap();
        p.end();
        p.hurry();
        assert_eq!(cpu_idle(), "1");
        assert!(Process::of(u32::MAX, None).is_err());
    }

    #[test]
    fn only_an_instances_own_firecracker_is_killed_by_pid() {
        let d = tempfile::tempdir().unwrap();
        assert!(
            !is_firecracker_of(std::process::id(), d.path()),
            "not named firecracker"
        );
        assert!(!is_firecracker_of(u32::MAX, d.path()));
        assert!(stray_firecrackers(d.path()).is_empty());
        assert!(!is_vmm(std::process::id()) && !is_vmm(u32::MAX));
    }

    /// A paused VM whose Firecracker is a thread here: it hears each request on its API socket, and answers
    /// that all went well if `serves`, told the VM's handler, says so.
    fn dumping(serves: impl Fn(&UffdServer) -> bool + Send + 'static) -> (tempfile::TempDir, Arc<Vm>) {
        #[derive(Debug)]
        struct Empty;
        impl PageSource for Empty {
            fn len(&self) -> u64 {
                0
            }
            fn read_at(&self, _: u64, _: &mut [u8]) -> Result<()> {
                Ok(())
            }
        }
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join(crate::uffd::SOCKET);
        let uffd = UffdServer::start(&sock, Arc::new(Empty), None, Duration::from_secs(60)).unwrap();
        let vm = Arc::new(Vm {
            pid: 0,
            dir: d.path().to_path_buf(),
            slot: Slot {
                n: 0,
                net: Default::default(),
            },
            child: None,
            memory: None,
            uffd: Some(uffd),
            hot: None,
            sandbox: None,
            cgroup: None,
            idle: None,
            spawner: None,
            oom: Who::Server,
        });
        let api = std::os::unix::net::UnixListener::bind(d.path().join(config::API_SOCK)).unwrap();
        let weak = Arc::downgrade(&vm);
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for mut s in api.incoming().flatten() {
                assert_ne!(std::io::Read::read(&mut s, &mut [0; 4096]).unwrap(), 0);
                let Some(vm) = weak.upgrade() else { return };
                if serves(vm.uffd.as_ref().unwrap()) {
                    std::io::Write::write_all(&mut s, b"HTTP/1.1 204 \r\n\r\n").unwrap();
                }
                // One that isn't answered stays open.
                open.push(s);
            }
        });
        (d, vm)
    }

    /// What such a server has is counted elsewhere, so its cgroup's limit would leave it next to nothing: its
    /// dump would all but stop.
    #[test]
    fn the_dump_of_a_server_in_huge_pages_is_never_slowed_down() {
        assert!(!may_be_slowed(Who::PooledServer));
        assert!(may_be_slowed(Who::Server) && may_be_slowed(Who::Helper));
    }

    /// The kernel's own count says so, whatever ended with the VM: what is told is why, in its place.
    #[test]
    fn a_vm_that_the_kernel_ended_for_want_of_memory_says_so() {
        use propel_proto::ErrorCode::GuestCrashed;
        let hier = tempfile::tempdir().unwrap();
        std::fs::write(hier.path().join("cgroup.controllers"), "memory").unwrap();
        let (_d, vm) = dumping(|uffd| {
            uffd.fail(PropelError::Internal("nobody reads it any more".into()));
            false
        });
        let mut vm = Arc::into_inner(vm).unwrap();
        vm.cgroup = Some(InstanceCgroup::create(hier.path(), "ins_a").unwrap());
        let say = |e: PropelError| (e.code(), e.to_string());
        let (_, before) = say(vm.crashed("firecracker exited (signal: 9)".into()));
        assert!(before.contains("exited (signal: 9)"), "{before}");
        assert!(!vm.out_of_memory());

        let events = vm.cgroup().unwrap().join("memory.events");
        std::fs::write(events, "oom 1\noom_kill 1\n").unwrap();
        let (code, why) = say(vm.crashed("firecracker exited (signal: 9)".into()));
        assert!(code == GuestCrashed && why.contains(crate::oom::ENDED), "{why}");
        assert!(!why.contains("signal"), "{why}");
        // A start that it ended, and a dump that lost its memory with it.
        let (_, why) = say(vm.check("during the boot", &[]).unwrap_err());
        assert!(
            why.contains(crate::oom::ENDED) && why.contains("during the boot"),
            "{why}"
        );
        let (code, why) = say(vm.explain(PropelError::Internal("connection reset".into())));
        assert!(code == GuestCrashed && why.contains(crate::oom::ENDED), "{why}");
    }

    #[test]
    fn a_booted_server_that_stays_gets_the_large_pages_it_missed() {
        let (_d, vm) = dumping(|_| true);
        let mut vm = Arc::into_inner(vm).unwrap();
        vm.settle();
        let (pages, told) = Pages::missing(vec![1 << 21, 2 << 21]);
        vm.memory = Some(pages);
        assert!(
            told.recv_timeout(Duration::from_millis(50)).is_err(),
            "not before"
        );
        vm.settle();
        let next = || told.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!((next(), next()), (1 << 21, 2 << 21));
    }

    #[test]
    fn a_kernel_is_up_once_guest_init_answers() {
        use std::io::{Read, Write};
        let d = tempfile::tempdir().unwrap();
        let uds = d.path().join(config::VSOCK_UDS);
        let up = kernel_is_up(uds.clone());
        assert!(!up(), "Firecracker doesn't run yet");
        let l = std::os::unix::net::UnixListener::bind(&uds).unwrap();
        std::thread::spawn(move || {
            // Nobody listens in the guest at first: Firecracker closes the connection.
            for (n, mut s) in l.incoming().flatten().enumerate() {
                let mut asks = [0; 64];
                let len = s.read(&mut asks).unwrap();
                assert_eq!(asks[..len], *format!("CONNECT {CONTROL_PORT}\n").as_bytes());
                if n > 0 {
                    s.write_all(b"OK 1073741824\n").unwrap();
                }
            }
        });
        assert!(!up());
        assert!(up());
    }

    /// The store is gone, and with it a page that only the dump asks for.
    fn fetch_failed() -> PropelError {
        PropelError::RemoteFetchFailed {
            message: "the store is gone".into(),
            chunk: Some(7),
        }
    }

    #[test]
    fn a_dump_ends_at_once_with_what_serves_its_memory() {
        let dst = StagingDir::new("/staging");
        let (_d, vm) = dumping(|_| true);
        assert_eq!(vm.snapshot(&dst, 1024).unwrap().mem, dst.mem());
        assert!(vm.pause().is_ok() && vm.memory_failure().is_none());

        let t = Instant::now();
        let (_d, vm) = dumping(|uffd| {
            uffd.fail(fetch_failed());
            false
        });
        assert!(!vm.lost().load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(vm.snapshot(&dst, 1024).unwrap_err(), fetch_failed());
        assert!(vm.lost().load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(vm.pause().unwrap_err(), fetch_failed());
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }

    #[test]
    fn a_dump_that_may_lack_pages_is_none_whatever_firecracker_says() {
        let (_d, vm) = dumping(|uffd| {
            uffd.fail(fetch_failed());
            true
        });
        let dumped = vm.snapshot(&StagingDir::new("/staging"), 1024);
        assert_eq!(dumped.unwrap_err(), fetch_failed());
    }

    /// Whoever hears of it, a restore, a server in use or its dump, hears the same of a store that failed. Of
    /// any other end each says what it was to it.
    #[test]
    fn a_vm_whose_memory_is_lost_says_why() {
        use propel_proto::ErrorCode::{GuestCrashed, RemoteFetchFailed, RestoreFailed};
        let code = |e: PropelError| (e.code(), e.to_string());
        let (_d, vm) = dumping(|_| true);
        assert!(vm.check_restoring("before it").is_err(), "it doesn't run");
        assert_eq!(code(vm.crashed("it exited".into())).0, GuestCrashed);

        vm.uffd.as_ref().unwrap().fail(fetch_failed());
        assert_eq!(vm.memory_failure(), Some(fetch_failed()));
        assert_eq!(vm.crashed("it exited".into()), fetch_failed());
        assert_eq!(vm.check_restoring("before it"), Err(fetch_failed()));
        assert_eq!(fetch_failed().code(), RemoteFetchFailed);

        // A chunk on the disk is damaged.
        let (_d, vm) = dumping(|_| true);
        let mut vm = Arc::into_inner(vm).unwrap();
        vm.uffd
            .as_ref()
            .unwrap()
            .fail(PropelError::Internal("chunk 7 is damaged".into()));
        let (gone, why) = code(vm.memory_failure().unwrap());
        assert!(gone == GuestCrashed && why.contains("exited"), "{why}");
        vm.pid = std::process::id();
        let (crashed, why) = code(vm.memory_failure().unwrap());
        assert!(crashed == GuestCrashed && why.contains("chunk 7"), "{why}");
        let (restored, why) = code(vm.check_restoring("before it").unwrap_err());
        assert!(restored == RestoreFailed && why.contains("chunk 7"), "{why}");
        // Not this process.
        vm.pid = 0;
    }

    /// A `runsc` running in an instance dir is the instance's: a script of that name (its comm)
    /// blocked on its stdin stands in for one.
    #[test]
    fn a_runsc_in_an_instance_dir_is_found_and_matched() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("runsc");
        crate::testkit::write_exe(&bin, "#!/bin/sh\nread -r _ || :\n");
        let dir = d.path().join("ins");
        std::fs::create_dir(&dir).unwrap();
        let mut child = std::process::Command::new(&bin)
            .current_dir(&dir)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        // `spawn` returns as the exec closes its files, just before the kernel renames the process.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !is_vmm(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(is_vmm(pid));
        assert!(is_firecracker_of(pid, &dir));
        assert!(!is_firecracker_of(pid, d.path()), "another instance's dir");
        assert_eq!(stray_firecrackers(d.path()), vec![pid]);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }
}
