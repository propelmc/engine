//! A real cold boot, on a machine that runs VMs. See the parent module for the sequence.

use super::server_log::ServerLog;
use super::signs::{Asker, Sign, Signs};
use super::{
    NOT_IN_TIME, STATE_FILE, SlotRelease, TAIL_LINES, Timings, boot_failure, check_extra_ports,
    explained_exit, explained_start, known_failure, ms, retire_sockets,
};
use crate::PropelError;
use crate::behind::Behind;
use crate::fc::config::{self, BootConfig};
use crate::gvisor::GvisorBoot;
use crate::mc::slp::{self, SlpResult};
use crate::net::forward::Forwarder;
use crate::net::slots::{Slot, SlotLock, SlotManager, SlotNet, lock_dir};
use crate::setup::RealRunner;
use crate::vmm::{API_TIMEOUT, Place, Vm};
use crate::vsock::{self, Control};
use propel_proto::control::{HealthResult, HelloResult, JavaState, LogLine, Op, ShutdownResult};
use propel_proto::guest::{GAME_PORT, GuestMode, LaunchEgress};
use propel_proto::vsock::CONTROL_PORT;
use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(50);
const HEALTH_EVERY: Duration = Duration::from_secs(1);
/// How often the control channel is retried while the guest's listener comes up.
const CONTROL_RETRY: Duration = Duration::from_millis(20);
/// One control request during boot; a timeout is retried at the next poll.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
/// From `shutdown`'s reply to Firecracker's exit (the guest syncs, unmounts and reboots).
const POWER_OFF_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct BootSpec {
    pub program: PathBuf,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub server_image: PathBuf,
    pub mode: GuestMode,
    pub vcpus: u32,
    pub mem_mib: u32,
    /// Boot the kernel without `init_on_free=1` ([`crate::vm::VmSpec::fast_boot`]).
    pub fast_boot: bool,
    pub net: SlotNet,
    pub slot: u16,
    /// The slot's egress; must match the image's launch config (its DNS assumes it).
    pub egress: LaunchEgress,
    /// Guest ports behind host ports `i = 1..` (the game port is always `i = 0`).
    pub extra_ports: Vec<u16>,
    /// The instance directory (Firecracker's cwd: sockets, logs, `state.json`). The caller
    /// owns it: a boot fills it and retires its sockets once the VM is gone, but never removes
    /// it.
    pub dir: PathBuf,
    pub id: String,
    /// Place the VM in its own cgroup when a cgroup2 hierarchy is writable.
    pub cgroup: bool,
    /// [`crate::vmm::Place::behind`].
    pub behind: Option<Arc<Behind>>,
    pub ready_timeout: Duration,
    /// Bind the slot's host ports and forward them once ready (run mode). A build's snapshot
    /// boot has no clients, so it doesn't.
    pub forward: bool,
    /// Run mode: ready on this log line (ANSI stripped) instead of a real SLP; both also need a sign that
    /// the server is up ([`Signs`]). A bake is ready with that sign alone, for which the line may count.
    pub ready_log: Option<regex::Regex>,
    /// [`crate::vm::VmSpec::fail_on_log`].
    pub fail_on_log: regex::RegexSet,
    pub started: crate::vm::Started,
    pub noted: crate::oom::Noted,
    /// A gVisor sandbox instead of a VM (`program`, `kernel`, `rootfs` and
    /// `server_image` unused).
    pub gvisor: Option<GvisorBoot>,
}

/// What a ready boot reports.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Booted {
    pub id: String,
    pub dir: PathBuf,
    pub mode: GuestMode,
    pub vm_pid: u32,
    pub slot: u16,
    pub netns: String,
    /// `10.201.<n>.2:25565` (Linux only).
    pub direct: SocketAddr,
    /// `127.0.0.1:<port_base + 20n>` (run mode only).
    pub host: Option<SocketAddr>,
    pub ports: Vec<PortMap>,
    pub egress: LaunchEgress,
    pub cgroup: Option<PathBuf>,
    pub guest: HelloResult,
    pub paper_done_secs: Option<f64>,
    pub slp: Option<SlpResult>,
    pub timings_ms: Timings,
    /// The Paper log offset where readiness was reached.
    pub log_offset: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PortMap {
    pub guest: u16,
    pub direct: SocketAddr,
    pub host: Option<SocketAddr>,
}

/// Everything a boot or a restore holds, from the slot lock on. One guard for a VM in progress
/// and a ready instance alike: dropping it releases everything in order — the forwarder first
/// (no client reaches a dying VM), the VM with all of its own ([`Vm`]), its capacity reservation
/// (its memory is free now), the slot's netns (or, for a pooled slot, handing it back), the
/// instance's sockets, and the slot lock last.
pub(crate) struct Held {
    pub(crate) forwarder: Option<Forwarder>,
    pub(crate) vm: Option<Vm>,
    pub(crate) admission: Option<crate::instance::host::Admission>,
    pub(crate) slot: Slot,
    pub(crate) dir: PathBuf,
    pub(crate) lock: Option<SlotLock>,
    /// A slot leased from the daemon's pool: handed back (with its forwarder) instead of torn
    /// down, once everything that used it is gone.
    pub(crate) release: Option<SlotRelease>,
    /// Told if the kernel ended its VM for want of memory.
    pub(crate) noted: crate::oom::Noted,
}

impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Held")
            .field("slot", &self.slot)
            .field("dir", &self.dir)
            .field("vm", &self.vm.as_ref().map(Vm::pid))
            .field("pooled", &self.release.is_some())
            .finish_non_exhaustive()
    }
}

impl Held {
    /// A guard holding just the slot (and its lock) so far.
    pub(crate) fn new(slot: Slot, dir: PathBuf, lock: SlotLock) -> Held {
        Held {
            forwarder: None,
            vm: None,
            admission: None,
            slot,
            dir,
            lock: Some(lock),
            release: None,
            noted: Default::default(),
        }
    }

    /// A guard for a slot leased from a pool: `release` hands it back when dropped.
    pub(crate) fn leased(slot: Slot, dir: PathBuf, release: SlotRelease) -> Held {
        Held {
            forwarder: None,
            vm: None,
            admission: None,
            slot,
            dir,
            lock: None,
            release: Some(release),
            noted: Default::default(),
        }
    }

    /// Its VM, once that started.
    pub(crate) fn vm(&self) -> &Vm {
        self.vm.as_ref().expect("a started VM")
    }

    pub(crate) fn vm_mut(&mut self) -> &mut Vm {
        self.vm.as_mut().expect("a started VM")
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // No new connection reaches the dying VM (a reset's hand-off holds them for the next
        // one); whether its ports stay open then is the pool's to say.
        let forwarder = self.forwarder.take();
        if let Some(f) = &forwarder {
            f.release();
        }
        if self.vm.as_ref().is_some_and(Vm::out_of_memory) {
            self.noted.note();
        }
        self.vm.take();
        self.admission.take();
        match self.release.take() {
            Some(release) => release(forwarder),
            None => {
                drop(forwarder);
                SlotManager {
                    net: self.slot.net,
                    runner: &RealRunner,
                }
                .teardown(&self.slot);
            }
        }
        retire_sockets(&self.dir);
        self.lock.take();
    }
}

/// A booted VM and everything it holds. Dropping it SIGKILLs Firecracker and releases the
/// slot, forwarder and cgroup; the instance directory stays (its owner removes it).
#[derive(Debug)]
pub struct Instance {
    pub booted: Booted,
    control: Control,
    held: Held,
    /// Of a bake, which ends the server.
    log: Option<ServerLog>,
}

impl Instance {
    /// Boots `spec` and waits until it is ready: in run mode the `Done (` line **and** a real
    /// SLP on the direct address; in bake mode the `Done (` line. What goes for a server that logs none:
    /// [`super::signs`]. `note`: as for [`crate::vm::Hypervisor::boot`].
    pub fn boot(spec: &BootSpec, note: &mut dyn FnMut(String)) -> crate::Result<Instance> {
        let t0 = Instant::now();
        check_extra_ports(&spec.extra_ports)?;
        let slot = spec.net.slot(spec.slot).map_err(PropelError::InvalidArgument)?;
        let lock = slot.lock(&lock_dir())?;
        let dir = spec.dir.clone();
        std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
        let mut held = Held::new(slot, dir.clone(), lock);
        held.noted = spec.noted.clone();
        let mgr = SlotManager {
            net: spec.net,
            runner: &RealRunner,
        };
        mgr.ensure(&slot)?;
        mgr.set_egress(&slot, spec.egress)?;
        if spec.mode == GuestMode::Run && spec.forward {
            let f = Forwarder::bind(Ipv4Addr::LOCALHOST, &slot.host_ports(1 + spec.extra_ports.len()))
                .map_err(|e| slot.cannot_listen(&e))?;
            // Held from the start; re-armed with the boot's own deadline at `InstanceStart`.
            f.starting(Instant::now() + API_TIMEOUT + spec.ready_timeout);
            held.forwarder = Some(f);
        }
        let prepare = t0.elapsed();

        let guest_ports: Vec<u16> = std::iter::once(GAME_PORT)
            .chain(spec.extra_ports.iter().copied())
            .collect();
        let place = Place {
            id: &spec.id,
            dir: &dir,
            slot: &slot,
            program: &spec.program,
            cgroup: spec.cgroup,
            behind: spec.behind.as_ref(),
            egress: spec.egress,
            ports: &guest_ports,
        };
        let cfg = BootConfig {
            kernel: spec.kernel.clone(),
            rootfs: spec.rootfs.clone(),
            server: spec.server_image.clone(),
            mode: spec.mode,
            vcpus: spec.vcpus,
            mem_mib: spec.mem_mib,
            fast_boot: spec.fast_boot,
        };
        let t_fork = Instant::now();
        let (vm, started) = Vm::boot(&place, &cfg, spec.gvisor.as_ref(), &mut |pid| {
            spec.started.tell(pid);
        })?;
        let vm = held.vm.insert(vm);
        let t_start = started.at;

        if let Some(line) = started.shortage.and_then(|s| s.line()) {
            note(line.to_owned());
        }
        let deadline = t_start + started.allow(spec.ready_timeout);
        if let Some(f) = &held.forwarder {
            f.starting(deadline);
        }
        let (mut control, hello) = connect_control(vm, deadline)?;
        let guest_hello = t_start.elapsed();

        let direct = vm.direct(GAME_PORT);
        let mut wait = ReadyWait::new(spec.mode, direct, spec.ready_log.clone());
        wait.fail_on = spec.fail_on_log.clone();
        wait.run(&mut control, vm, t_start, deadline)?;
        // Once for a build: not for its bake as well.
        if spec.mode == GuestMode::Run
            && let Some(line) = wait.sign.and_then(Sign::note)
        {
            note(line);
        }
        if wait.slp.is_none() && spec.mode == GuestMode::Run {
            // Ready by log line: the protocol number, and whether it answers pings at all.
            wait.slp = (0..3).find_map(|_| slp::ping(direct, slp::ANSWER_TIMEOUT).ok());
        }
        let ready = t_fork.elapsed();

        let forwarded = |i: u16| {
            held.forwarder
                .as_ref()
                .map(|_| SocketAddr::from((Ipv4Addr::LOCALHOST, slot.host_port(i))))
        };
        let ports: Vec<PortMap> = guest_ports
            .iter()
            .copied()
            .zip(0u16..)
            .map(|(g, i)| PortMap {
                guest: g,
                direct: vm.direct(g),
                host: forwarded(i),
            })
            .collect();
        if let Some(f) = &held.forwarder {
            f.live(ports.iter().map(|p| Some(p.direct)).collect());
        }

        let booted = Booted {
            id: spec.id.clone(),
            dir: dir.clone(),
            mode: spec.mode,
            vm_pid: vm.pid(),
            slot: spec.slot,
            netns: slot.netns(),
            direct,
            host: forwarded(0),
            ports,
            egress: spec.egress,
            cgroup: vm.cgroup(),
            guest: hello,
            paper_done_secs: wait.signs.done().map(|(_, secs)| secs),
            slp: wait.slp.take(),
            timings_ms: Timings {
                prepare_ms: ms(prepare),
                spawn_ms: ms(started.spawn),
                configure_ms: ms(started.configure),
                instance_start_ms: ms(started.run),
                guest_hello_ms: ms(guest_hello),
                done_ms: wait.signs.done().map(|(at, _)| ms(at)),
                slp_ms: wait.slp_at.map(ms),
                boot_ms: ms(ready),
                total_ms: ms(t0.elapsed()),
            },
            log_offset: wait.offset,
        };
        crate::fsx::write_json_volatile(&dir.join(STATE_FILE), &booted, 0o644)?;
        let log = (spec.mode == GuestMode::Bake)
            .then(|| ServerLog::follow(dir.join(config::VSOCK_UDS), wait.offset, wait.tail));
        Ok(Instance {
            booted,
            control,
            held,
            log,
        })
    }

    /// `None` while the VM runs, else its program's exit status.
    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.held.vm_mut().exited()
    }

    pub fn control(&mut self) -> &mut Control {
        &mut self.control
    }

    /// The VM with all it holds, as [`crate::vm::RunningVm`].
    pub(crate) fn into_vm(self, handle: crate::vm::VmHandle, mem_mib: u32) -> crate::vm::host::HeldVm {
        crate::vm::host::HeldVm {
            handle,
            _control: Some(self.control),
            held: self.held,
            mem_mib,
        }
    }

    /// SIGKILL and reap the VM, then release everything else; how it ended (`None` if it was
    /// already reaped).
    pub fn kill(mut self) -> Option<std::process::ExitStatus> {
        self.held.vm_mut().stop()
    }

    /// Bake mode: `shutdown` (init stops Paper, syncs, unmounts and reboots), then wait for
    /// Firecracker to exit cleanly. Returns Paper's exit code, and the end of its log if
    /// that isn't 0.
    pub fn finish_bake(mut self, timeout: Duration) -> crate::Result<(i32, Vec<String>)> {
        let r: crate::Result<ShutdownResult> = self.control.call(
            Op::Shutdown {
                timeout_ms: crate::error::duration_ms(timeout),
            },
            timeout + Duration::from_secs(10),
        );
        let r = r.map_err(|e| {
            let e = match e {
                PropelError::Timeout { .. } => {
                    PropelError::Internal(format!("it still ran after {} s", timeout.as_secs()))
                }
                e => e,
            };
            self.bake_failure("stopping the server failed", e)
        })?;
        let dir = self.booted.dir.clone();
        let t = Instant::now();
        let status = loop {
            if let Some(st) = self.exited() {
                break st;
            }
            if super::stop_requested() {
                return Err(known_failure(
                    super::stop_message("while the guest powered off"),
                    &dir,
                    &self.logged(),
                ));
            }
            if t.elapsed() > POWER_OFF_TIMEOUT {
                return Err(boot_failure(
                    format!(
                        "the guest did not power off within {} s of shutdown",
                        POWER_OFF_TIMEOUT.as_secs()
                    ),
                    &dir,
                    &self.logged(),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // A guest reboot is Firecracker's clean exit; anything else (a crash, a signal) may
        // have left the drive mid-write.
        if !status.success() {
            return Err(boot_failure(
                format!("{} exited ({status}) after shutdown", self.held.vm().name()),
                &dir,
                &self.logged(),
            ));
        }
        let failed = r.exit_code != 0;
        Ok((r.exit_code, if failed { self.logged() } else { Vec::new() }))
    }

    /// The end of a bake's server log.
    fn logged(&self) -> Vec<String> {
        self.log.as_ref().map(ServerLog::tail).unwrap_or_default()
    }

    /// What is reported when `what`, done to a bake's server that was up, failed with `e`: with the logs, and that
    /// the server or its VM ended, if that is behind it.
    pub(crate) fn bake_failure(&self, what: &str, e: PropelError) -> PropelError {
        if super::stop_requested() {
            return e;
        }
        let (dir, log) = (&self.booted.dir, self.logged());
        let e = match e {
            PropelError::Internal(_) | PropelError::Timeout { .. } => {
                boot_failure(format!("{what}: {}", e.bare_message()), dir, &log)
            }
            e => e,
        };
        let e = super::explained_first_start(e, dir);
        let gone = self.held.vm().check("during the server's first start", &log);
        match gone {
            Err(gone) if super::is_of_the_machine(&gone) => gone,
            _ => e,
        }
    }

    /// A failure report for an instance that died after it was ready.
    pub fn crashed(&self, status: std::process::ExitStatus) -> PropelError {
        let vm = self.held.vm();
        vm.crashed(format!("{} exited ({status})", vm.name()))
    }
}

/// The guest's control channel, retried every [`CONTROL_RETRY`] until its listener exists (it
/// comes up a second or so after `InstanceStart`), Firecracker dies, a stop is requested, or
/// `deadline`. Once connected, `hello` is definitive: a protocol mismatch is not retried.
fn connect_control(vm: &Vm, deadline: Instant) -> crate::Result<(Control, HelloResult)> {
    let dir = vm.dir();
    let uds = dir.join(config::VSOCK_UDS);
    let what = "before the guest answered";
    let stream = vsock::connect_with(
        &uds,
        CONTROL_PORT,
        deadline.saturating_duration_since(Instant::now()),
        CONTROL_RETRY,
        || vm.check(what, &[]),
    )
    .map_err(|e| match e {
        PropelError::Timeout { .. } => boot_failure(
            format!("the guest's control channel never answered: {e}"),
            dir,
            &[],
        ),
        other => other,
    })?;
    let mut c = Control::on(stream)?;
    let hello = c.hello(CONTROL_TIMEOUT)?;
    Ok((c, hello))
}

/// Waits until the server of `vm`, which boots since `t_start` and answers no status pings, has logged `line`, a
/// regex, and is up ([`super::signs`]).
pub(crate) fn await_line(vm: &Vm, line: &str, t_start: Instant, timeout: Duration) -> crate::Result<()> {
    let line = regex::Regex::new(line).map_err(|e| PropelError::Internal(format!("up_by_line: {e}")))?;
    let deadline = t_start + timeout;
    let (mut control, _) = connect_control(vm, deadline)?;
    ReadyWait::new(GuestMode::Durable, vm.direct(GAME_PORT), Some(line)).run(
        &mut control,
        vm,
        t_start,
        deadline,
    )
}

/// How long a boot that logged a [`BootSpec::fail_on_log`] line goes on, for the rest of what it
/// has to say about it.
const FAIL_ON_LOG_REST: Duration = Duration::from_secs(1);

/// The readiness poll: the server's log through `logs`, `health` once a second, and in run mode —
/// once `Done (` is logged — a real SLP every poll.
struct ReadyWait {
    mode: GuestMode,
    direct: SocketAddr,
    signs: Signs,
    /// Until `Done (` is logged.
    asker: Option<Asker>,
    /// By what it counts as up, once it is ready.
    sign: Option<Sign>,
    /// A line that ends the boot, and the one that did.
    fail_on: regex::RegexSet,
    failed: Option<(Duration, String)>,
    offset: u64,
    tail: VecDeque<String>,
    slp_at: Option<Duration>,
    slp: Option<SlpResult>,
}

impl ReadyWait {
    fn new(mode: GuestMode, direct: SocketAddr, line: Option<regex::Regex>) -> Self {
        ReadyWait {
            mode,
            direct,
            signs: Signs::new(line),
            asker: None,
            sign: None,
            fail_on: regex::RegexSet::empty(),
            failed: None,
            offset: 0,
            tail: VecDeque::with_capacity(TAIL_LINES),
            slp_at: None,
            slp: None,
        }
    }

    fn tail_vec(&self) -> Vec<String> {
        self.tail.iter().cloned().collect()
    }

    /// Whether a `fail_on` line was logged, and what follows it (a stack trace, its `Caused by:`)
    /// had [`FAIL_ON_LOG_REST`] to be logged.
    fn failed(&self, since_start: Duration) -> bool {
        self.failed
            .as_ref()
            .is_some_and(|(at, _)| since_start.saturating_sub(*at) >= FAIL_ON_LOG_REST)
    }

    /// How the boot ended: a `fail_on` line is why, whatever came of it since (the server exited,
    /// the VM is off, the time is up) but a stop.
    fn verdict(&self, end: crate::Result<()>, dir: &Path) -> crate::Result<()> {
        let Some((_, line)) = &self.failed else {
            return end;
        };
        match end {
            Ok(()) if super::stop_requested() => Err(super::stopped("during boot")),
            Err(e) if super::stop_requested() || !matches!(e, PropelError::BootFailed { .. }) => Err(e),
            _ => Err(known_failure(
                format!("the server logged: {line}"),
                dir,
                &self.tail_vec(),
            )),
        }
    }

    /// By what it is ready at `now`, if it is.
    fn ready(&self, now: Duration) -> Option<Sign> {
        let sign = self.signs.up(now).filter(|_| self.failed.is_none())?;
        let is_ready = match self.mode {
            GuestMode::Bake => true,
            GuestMode::Run | GuestMode::Durable => {
                self.signs.is_line_there() && (self.signs.has_line() || self.slp_at.is_some())
            }
        };
        is_ready.then_some(sign)
    }

    fn observe(&mut self, l: LogLine, since_start: Duration) {
        let text = crate::console::strip_ansi(&l.text);
        self.signs.logged(&text, since_start);
        if self.failed.is_none() && self.fail_on.is_match(&text) {
            // The report starts at this line: what came before doesn't explain it.
            self.tail.clear();
            self.failed = Some((since_start, text));
        }
        if self.tail.len() == TAIL_LINES {
            if self.failed.is_some() {
                return;
            }
            self.tail.pop_front();
        }
        self.tail.push_back(l.text);
    }

    /// A control request's error: a timeout is retried next poll, anything else (a closed
    /// channel, a guest error) ends the boot with the log tail. The VM goes with its server, so that may be
    /// all that is seen of a server that exited.
    fn transient<T>(&self, r: crate::Result<T>, dir: &Path) -> crate::Result<Option<T>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(PropelError::Timeout { .. }) => Ok(None),
            Err(e) => {
                let e = format!("the guest's control channel failed during boot: {e}");
                Err(explained_start(boot_failure(e, dir, &self.tail_vec()), dir))
            }
        }
    }

    fn run(&mut self, c: &mut Control, vm: &Vm, t_start: Instant, deadline: Instant) -> crate::Result<()> {
        let end = self.until_ready(c, vm, t_start, deadline);
        self.verdict(end, vm.dir())
    }

    /// Reads what was logged since; whether that was all (`false`: the guest took too long).
    fn drain(&mut self, c: &mut Control, dir: &Path, t_start: Instant) -> crate::Result<bool> {
        let drained = c.drain_logs(self.offset, CONTROL_TIMEOUT, |l| {
            self.observe(l, t_start.elapsed());
            Ok(())
        });
        let next = self.transient(drained, dir)?;
        self.offset = next.unwrap_or(self.offset);
        Ok(next.is_some())
    }

    /// Takes in what the [`Asker`] heard. An answer that no steady ones followed isn't kept: the server may
    /// still log `Done (`, and then answers one more.
    fn listen(&mut self, t_start: Instant) {
        for (at, answer) in self.asker.iter().flat_map(Asker::heard) {
            let at = at.saturating_duration_since(t_start);
            self.signs.pinged(answer.is_some(), at);
            if self.signs.up(at) == Some(Sign::Answers) && answer.is_some() {
                self.slp_at.get_or_insert(at);
                self.slp = answer;
            }
        }
    }

    /// Until it is ready or [`ReadyWait::failed`].
    fn until_ready(
        &mut self,
        c: &mut Control,
        vm: &Vm,
        t_start: Instant,
        deadline: Instant,
    ) -> crate::Result<()> {
        let dir = vm.dir();
        let mut last_health: Option<Instant> = None;
        self.asker = Some(Asker::start(self.direct));
        loop {
            let runs = vm.check("during boot", &self.tail_vec());
            runs.map_err(|e| explained_start(e, dir))?;
            self.drain(c, dir, t_start)?;
            if self.failed(t_start.elapsed()) {
                return Ok(());
            }
            if self.signs.done().is_some() {
                self.asker = None;
                if self.mode != GuestMode::Bake
                    && !self.signs.has_line()
                    && self.slp_at.is_none()
                    && let Ok(s) = slp::ping(self.direct, slp::ANSWER_TIMEOUT)
                {
                    self.slp_at = Some(t_start.elapsed());
                    self.slp = Some(s);
                }
            } else {
                self.listen(t_start);
            }
            // What it logged up to here counts too: a ping takes a while.
            self.sign = self.ready(t_start.elapsed());
            if self.sign.is_some() && !self.fail_on.is_empty() {
                let is_all = self.drain(c, dir, t_start)?;
                self.sign = self.ready(t_start.elapsed()).filter(|_| is_all);
            }
            if self.sign.is_some() {
                return Ok(());
            }
            if last_health.is_none_or(|t| t.elapsed() >= HEALTH_EVERY) {
                last_health = Some(Instant::now());
                let h = c.call::<HealthResult>(Op::Health, CONTROL_TIMEOUT);
                if let Some(h) = self.transient(h, dir)?
                    && h.java.state == JavaState::Exited
                {
                    // What it logged last is why.
                    let _ = c.drain_logs(self.offset, CONTROL_TIMEOUT, |l| {
                        self.observe(l, t_start.elapsed());
                        Ok(())
                    });
                    let code = h.java.exit_code.unwrap_or(-1);
                    let e = format!("the server exited with {code} before it was ready");
                    let e = boot_failure(e, dir, &self.tail_vec());
                    // The guest may still be about to say why.
                    return Err(explained_exit(e, dir));
                }
            }
            if Instant::now() >= deadline {
                return Err(boot_failure(
                    format!("{NOT_IN_TIME}: {}", self.signs.missing()),
                    dir,
                    &self.tail_vec(),
                ));
            }
            std::thread::sleep(POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guard tears down everything it holds and leaves the instance directory. Real `ip`
    /// commands (CI's `netns` job runs the ignored tests as root).
    #[test]
    #[ignore = "needs root and iproute2"]
    fn the_guard_releases_the_slot_and_the_lock_on_drop() {
        let net = SlotNet::default();
        let slot = net.slot(251).unwrap();
        let d = tempfile::tempdir().unwrap();
        let locks = d.path().join("locks");
        let mgr = SlotManager {
            net,
            runner: &RealRunner,
        };
        mgr.ensure(&slot).unwrap();
        std::fs::write(d.path().join(config::VSOCK_UDS), "").unwrap();
        let held = Held::new(slot, d.path().to_path_buf(), slot.lock(&locks).unwrap());
        assert!(slot.exists());
        assert!(slot.lock(&locks).is_err(), "held");
        drop(held);
        assert!(!slot.exists(), "the slot is torn down");
        assert!(
            !d.path().join(config::VSOCK_UDS).exists(),
            "the sockets are retired"
        );
        assert!(d.path().exists(), "the instance dir stays");
        slot.lock(&locks).unwrap();
    }

    fn line(t: &str) -> LogLine {
        LogLine {
            offset: 0,
            text: t.to_owned(),
        }
    }

    fn waiting(mode: GuestMode, ready_log: Option<&str>) -> ReadyWait {
        let re = ready_log.map(|re| regex::Regex::new(re).unwrap());
        ReadyWait::new(mode, "10.201.0.2:25565".parse().unwrap(), re)
    }

    #[test]
    fn readiness_needs_done_and_in_run_mode_an_slp() {
        let at = Duration::from_millis;
        let mut w = waiting(GuestMode::Run, None);
        w.observe(line("[INFO]: Loading"), at(5));
        assert_eq!(w.ready(at(5)), None);
        w.observe(line(r#"[INFO]: Done (1.5s)! For help, type "help""#), at(9));
        assert_eq!(w.ready(at(9)), None, "run mode also needs the SLP");
        w.slp_at = Some(at(11));
        assert_eq!(w.ready(at(11)), Some(Sign::Done));
        let mut b = waiting(GuestMode::Bake, None);
        b.observe(line(r#"Done (2s)! For help"#), at(0));
        assert_eq!(b.ready(at(0)), Some(Sign::Done));
        // The tail keeps the last TAIL_LINES lines.
        for i in 0..TAIL_LINES + 5 {
            b.observe(line(&format!("l{i}")), at(0));
        }
        assert_eq!(b.tail.len(), TAIL_LINES);
        assert_eq!(b.tail.back().cloned(), Some(format!("l{}", TAIL_LINES + 4)));
    }

    #[test]
    fn a_log_condition_replaces_the_slp_and_still_needs_done() {
        let at = Duration::from_millis;
        let mut w = waiting(GuestMode::Run, Some("^Timings Reset$"));
        w.observe(line("\x1b[32mTimings Reset\x1b[0m"), at(3));
        assert!(w.signs.is_line_there(), "matched ANSI-stripped");
        assert_eq!(w.ready(at(3)), None, "Done ( is still required");
        w.observe(line("Done (1.0s)! For help"), at(4));
        assert_eq!(w.ready(at(4)), Some(Sign::Done));
        assert!(w.slp_at.is_none());
        // Its server may never log that line in the bake: there it's only one more sign.
        let mut b = waiting(GuestMode::Bake, Some("^Timings Reset$"));
        b.observe(line("Done (1.0s)! For help"), at(4));
        assert_eq!(b.ready(at(4)), Some(Sign::Done));
    }

    #[test]
    fn a_server_without_done_is_ready_by_steady_answers_and_the_recipes_line() {
        let at = Duration::from_secs;
        for ready_log in [None, Some("open")] {
            let mut w = waiting(GuestMode::Run, ready_log);
            w.signs.pinged(true, at(1));
            w.signs.pinged(true, at(9));
            w.slp_at = Some(at(9));
            assert_eq!(
                w.ready(at(9)).is_none(),
                ready_log.is_some(),
                "the line has to come"
            );
            w.observe(line("The realm is open"), at(10));
            assert_eq!(w.ready(at(10)), Some(Sign::Answers));
        }
        let mut b = waiting(GuestMode::Bake, Some("open"));
        b.signs.pinged(true, at(1));
        b.signs.pinged(true, at(9));
        assert_eq!(b.ready(at(9)), Some(Sign::Answers));
    }

    #[test]
    fn a_fail_on_log_line_ends_the_boot_with_what_follows_it() {
        let d = tempfile::tempdir().unwrap();
        let at = Duration::from_secs;
        let mut w = waiting(GuestMode::Run, None);
        w.fail_on = regex::RegexSet::new(["^Could not load"]).unwrap();
        w.observe(line("Loading plugins"), at(1));
        assert!(!w.failed(at(9)) && w.verdict(Ok(()), d.path()).is_ok());
        w.observe(line("\x1b[31mCould not load 'a.jar'\x1b[0m"), at(10));
        w.observe(line("Caused by: ClassNotFoundException: a.B"), at(10));
        w.observe(line("Done (1.0s)! For help"), at(10));
        w.slp_at = Some(at(10));
        assert_eq!(w.ready(at(10)), None, "ready or not, it failed");
        assert!(!w.failed(at(10)), "its stack trace may still come");
        // However much it logs after it, the report starts at the line.
        for i in 0..TAIL_LINES {
            w.observe(line(&format!("l{i}")), at(10));
        }
        assert!(w.failed(at(11)));
        // The line is why, also when the server exited over it meanwhile.
        let exited = boot_failure("firecracker exited during boot".into(), d.path(), &[]);
        for end in [Ok(()), Err(exited)] {
            let e = w.verdict(end, d.path()).unwrap_err();
            assert!(
                e.to_string()
                    .contains("the server logged: Could not load 'a.jar'"),
                "{e}"
            );
        }
        // A stop is told as one, also when it comes as the boot had ended: never as ready.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let e = crate::boot::with_cancel(stop, || w.verdict(Ok(()), d.path())).unwrap_err();
        assert!(e.to_string().contains("stopped (cancelled) during boot"), "{e}");
        let Err(PropelError::BootFailed { message, log_tail }) = w.verdict(Ok(()), d.path()) else {
            panic!("not failed");
        };
        assert_eq!(message, "the server logged: Could not load 'a.jar'");
        let paper: Vec<&str> = log_tail
            .iter()
            .filter_map(|l| l.strip_prefix("paper: "))
            .collect();
        assert_eq!(
            paper[..2],
            ["Could not load 'a.jar'", "Caused by: ClassNotFoundException: a.B"]
        );
        assert_eq!(paper.len(), TAIL_LINES);
    }

    #[test]
    fn control_timeouts_are_retried_and_other_errors_end_the_boot() {
        let d = tempfile::tempdir().unwrap();
        let w = waiting(GuestMode::Bake, None);
        assert_eq!(w.transient(Ok(3), d.path()).unwrap(), Some(3));
        let t: crate::Result<u8> = Err(PropelError::timeout("x", Duration::ZERO));
        assert_eq!(w.transient(t, d.path()).unwrap(), None);
        let e: crate::Result<u8> = Err(PropelError::Internal(vsock::CHANNEL_CLOSED.into()));
        let e = w.transient(e, d.path()).unwrap_err();
        assert!(matches!(e, PropelError::BootFailed { .. }), "{e:?}");
        assert!(e.to_string().contains(vsock::CHANNEL_CLOSED), "{e}");

        // The guest was off before anybody had asked it how the server is.
        std::fs::write(d.path().join(config::SERIAL_LOG), "the JVM exited with 7\n").unwrap();
        let e: crate::Result<u8> = Err(PropelError::Internal(vsock::CHANNEL_CLOSED.into()));
        let e = w.transient(e, d.path()).unwrap_err().to_string();
        let gone = "boot failed: the server exited with 7 before it was ready: the guest's control channel";
        assert!(e.starts_with(gone), "{e}");
    }
}
