//! [`Hypervisor`] over what runs VMs here ([`crate::vmm`]): a cold boot is [`Instance::boot`] in the
//! first free slot, a build's clone the same restore that an instance gets, without what makes one of
//! it (no forwarder, no metadata). A snapshot is written by the paused VM, which is then killed. There
//! is no call that moves a VM back to running.

use crate::behind::Behind;
use crate::boot::host::{BootSpec, Held, Instance};
use crate::boot::{boot_failure, ms};
use crate::first::First;
use crate::gvisor::GvisorBoot;
use crate::instance::SpawnSpec;
use crate::net::slots::{MAX_SLOTS, SlotManager, SlotNet, lock_dir};
use crate::setup::RealRunner;
use crate::vm::{
    BakeReport, CloneMemory, CloneSpec, Exited, Hypervisor, PausedVm, Ready, RunningVm, SnapshotFiles,
    StagingDir, VmHandle, VmSpec,
};
use crate::vmm::{Place, Vm};
use crate::vsock::Control;
use crate::{PropelError, Result};
use propel_proto::api::MemoryBacking;
use propel_proto::guest::{GAME_PORT, GuestMode};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// How long a bake's guest gets to stop Paper and power off.
const BAKE_SHUTDOWN: Duration = Duration::from_secs(120);

/// This machine's hypervisor with the installed runtime assets.
#[derive(Debug, Clone)]
pub struct HostVms {
    pub program: PathBuf,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub net: SlotNet,
    /// Instance dirs live under it (`/run/propel/instances`).
    pub instances: PathBuf,
    pub cgroup: bool,
    /// Whose VMs they are, if they give way to everything else ([`crate::vmm::Place::behind`]).
    pub behind: Option<Arc<Behind>>,
    /// gVisor instead: sandboxes from this runtime (`program`, `kernel` and `rootfs`
    /// unused).
    pub gvisor: Option<crate::gvisor::Runtime>,
    /// Whether the kernel ended one of its VMs for want of memory.
    pub noted: crate::oom::Noted,
}

impl HostVms {
    fn spec_with(&self, s: &VmSpec, mode: GuestMode, slot: u16, gvisor: Option<GvisorBoot>) -> BootSpec {
        BootSpec {
            gvisor,
            program: self.program.clone(),
            kernel: self.kernel.clone(),
            rootfs: self.rootfs.clone(),
            server_image: s.server_image.clone(),
            mode,
            vcpus: s.vcpus,
            mem_mib: s.mem_mib,
            fast_boot: s.fast_boot,
            net: self.net,
            slot,
            egress: s.egress,
            extra_ports: s.extra_ports.clone(),
            dir: self.instances.join(&s.id),
            id: s.id.clone(),
            cgroup: self.cgroup,
            behind: self.behind.clone(),
            ready_timeout: s.ready_timeout,
            forward: false,
            ready_log: match &s.ready {
                Ready::Slp => None,
                Ready::Log(re) => Some(re.clone()),
            },
            fail_on_log: s.fail_on_log.clone(),
            started: s.started.clone(),
            noted: self.noted.clone(),
        }
    }

    /// Boots in the first slot nobody holds.
    fn boot_any(
        &self,
        s: &VmSpec,
        mode: GuestMode,
        gvisor: Option<GvisorBoot>,
        note: &mut dyn FnMut(String),
    ) -> Result<Instance> {
        self.in_any_slot(&s.id, |slot| {
            Instance::boot(&self.spec_with(s, mode, slot, gvisor.clone()), note)
        })
    }

    /// What `start` makes of the first slot nobody holds, for the VM `id`.
    fn in_any_slot<T>(&self, id: &str, mut start: impl FnMut(u16) -> Result<T>) -> Result<T> {
        for slot in 0..MAX_SLOTS {
            match start(slot) {
                Err(PropelError::InUse { kind, .. }) if kind == crate::net::slots::SLOT_KIND => continue,
                Err(e) => {
                    // The error carries the logs' tails; the dir has nothing else.
                    let _ = std::fs::remove_dir_all(self.instances.join(id));
                    return Err(e);
                }
                ok => return ok,
            }
        }
        Err(PropelError::CapacityExhausted {
            unit: "slots".into(),
            resource: "network slots".into(),
            need: 1,
            available: 0,
            retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
        })
    }

    /// Restores `s` in slot `n`.
    fn restore_in(&self, s: &CloneSpec, n: u16) -> Result<HeldVm> {
        let t = Instant::now();
        let slot = self.net.slot(n).map_err(PropelError::InvalidArgument)?;
        let lock = slot.lock(&lock_dir())?;
        let dir = self.instances.join(&s.id);
        std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
        let mut held = Held::new(slot, dir.clone(), lock);
        held.noted = self.noted.clone();
        let slots = SlotManager {
            net: self.net,
            runner: &RealRunner,
        };
        slots.ensure(&slot)?;
        slots.set_egress(&slot, s.egress)?;
        let spec = self.restore_spec(s);
        let place = Place {
            id: &s.id,
            dir: &dir,
            slot: &slot,
            program: &self.program,
            cgroup: self.cgroup,
            behind: self.behind.as_ref(),
            egress: s.egress,
            ports: &spec.ports,
        };
        let (vm, _) = Vm::restore(&place, &spec, &mut |pid| s.started.tell(pid))?;
        let vm = held.vm.insert(vm);
        let slp = crate::instance::host::settle_in(vm, &s.id, s.ready_timeout, s.is_silent)?;
        let handle = VmHandle {
            id: s.id.clone(),
            dir,
            pid: vm.pid(),
            slot: n,
            direct: vm.direct(GAME_PORT),
            log_offset: 0,
            boot_ms: ms(t.elapsed()),
            paper_done_secs: None,
            slp,
        };
        Ok(HeldVm {
            handle,
            _control: None,
            held,
            mem_mib: s.mem_mib,
        })
    }

    /// `s` as an instance's restore is asked for. What isn't about the VM isn't read.
    fn restore_spec(&self, s: &CloneSpec) -> SpawnSpec {
        let (hot, chunks) = match &s.memory {
            CloneMemory::Hot(file) => (file.clone(), None),
            CloneMemory::Chunks(dir) => (PathBuf::new(), Some(dir.clone())),
        };
        SpawnSpec {
            id: s.id.clone(),
            name: None,
            owner: None,
            snapshot: String::new(),
            snapshot_name: None,
            program: self.program.clone(),
            vmstate: s.vmstate.clone(),
            hot,
            drives: s.drives.clone(),
            memory_backing: if chunks.is_some() {
                MemoryBacking::Uffd4k
            } else {
                MemoryBacking::File4k
            },
            backing_reason: None,
            mem_mib: s.mem_mib,
            loads: Default::default(), // of a server; the build holds room for all of it
            nonzero_bytes: 0,
            ports: std::iter::once(GAME_PORT)
                .chain(s.extra_ports.iter().copied())
                .collect(),
            egress: s.egress,
            slot: None,
            clock_offset_ms: 0,
            clock_from: Default::default(),
            inject_entropy: true,
            wait_ready: true,
            timeout_ms: crate::error::duration_ms(s.ready_timeout),
            up_by_line: None, // of a server, too
            started_mono_ns: 0,
            warm_ms: None,
            queued_ms: None,
            log_offset: None,
            created_at: None,
            run_dir: PathBuf::new(),
            cgroup: self.cgroup,
            chunks,
            huge_blocks: false, // of a hot file; chunks have that size
            volume_disk: None,
            keep_slot: false,
            metadata: None,
            metadata_version: 1,
            pages: None,
            gvisor: None,
        }
    }

    /// A run-mode gVisor boot of `image`: its sandbox root (built once per image).
    fn gvisor_run(&self, rt: &crate::gvisor::Runtime, image: &std::path::Path) -> Result<GvisorBoot> {
        let root = crate::gvisor::host::ensure_root(rt, image)?;
        let launch = crate::gvisor::read_launch(
            &root,
            std::path::Path::new(propel_proto::guest::SERVER_DIR.trim_start_matches('/')),
        )?;
        Ok(GvisorBoot {
            runsc: rt.runsc.clone(),
            root,
            server_bind: None,
            run_mib: launch.vm.run_mib,
            tmp_mib: launch.vm.tmp_mib,
        })
    }

    /// A gVisor bake: the image unpacked beside it, mounted read-write over the bare rootfs,
    /// then packed back into the image (same size) once the guest powered off cleanly.
    fn gvisor_bake(
        &self,
        rt: &crate::gvisor::Runtime,
        spec: &VmSpec,
        note: &mut dyn FnMut(String),
        during: &mut dyn FnMut(&VmHandle) -> Result<()>,
    ) -> Result<BakeReport> {
        crate::gvisor::host::ensure_rootfs(rt)?;
        let img = &spec.server_image;
        // The guest (root in its sandbox) writes the server dir through the gofer: kept behind
        // a 0700 parent, so no other host user reaches what it makes there (a setuid file).
        let private = img.with_extension("d");
        let _ = std::fs::remove_dir_all(&private);
        let _guard = crate::fsx::RemoveOnDrop::new(&private);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&private)
                .map_err(|e| PropelError::io("create", &private, e))?;
        }
        let scratch = private.join("server");
        crate::gvisor::host::unpack(img, &scratch)?;
        let launch = crate::gvisor::read_launch(&scratch, std::path::Path::new(""))?;
        let g = GvisorBoot {
            runsc: rt.runsc.clone(),
            root: rt.rootfs_dir.clone(),
            server_bind: Some(scratch.clone()),
            run_mib: launch.vm.run_mib,
            tmp_mib: launch.vm.tmp_mib,
        };
        let report = self.finish_bake(self.boot_any(spec, GuestMode::Bake, Some(g), note)?, during)?;
        if report.paper_exit_code == 0 {
            let mib = std::fs::metadata(img)
                .map_err(|e| PropelError::io("stat", img, e))?
                .len()
                >> 20;
            crate::tool::mke2fs(&crate::boot::mke2fs_options(), &scratch, img, mib)?;
        }
        Ok(report)
    }

    /// Runs `during` against the ready server, then shuts the bake down and reports it.
    fn finish_bake(
        &self,
        inst: Instance,
        during: &mut dyn FnMut(&VmHandle) -> Result<()>,
    ) -> Result<BakeReport> {
        // A failure drops (kills) the VM.
        during(&handle(&inst)).map_err(|e| inst.bake_failure("the warmup join failed", e))?;
        let dir = inst.booted.dir.clone();
        let (boot_ms, done) = (inst.booted.timings_ms.boot_ms, inst.booted.paper_done_secs);
        let ended = inst.finish_bake(BAKE_SHUTDOWN);
        // Read before the dir goes: the build reports it when Paper exited non-zero.
        let log_tail = crate::boot::tail(&dir.join(crate::fc::config::SERIAL_LOG), crate::boot::TAIL_LINES);
        let _ = std::fs::remove_dir_all(&dir);
        let (paper_exit_code, server_log) = ended?;
        Ok(BakeReport {
            boot_ms,
            paper_done_secs: done,
            paper_exit_code,
            log_tail,
            server_log,
        })
    }
}

fn handle(i: &Instance) -> VmHandle {
    let b = &i.booted;
    VmHandle {
        id: b.id.clone(),
        dir: b.dir.clone(),
        pid: b.vm_pid,
        slot: b.slot,
        direct: b.direct,
        log_offset: b.log_offset,
        boot_ms: b.timings_ms.boot_ms,
        paper_done_secs: b.paper_done_secs,
        slp: b.slp.clone(),
    }
}

fn exited(st: Option<std::process::ExitStatus>) -> Exited {
    st.map_or_else(Exited::default, Exited::from_status)
}

impl Hypervisor for HostVms {
    fn backend(&self) -> propel_proto::api::BackendId {
        match self.gvisor {
            Some(_) => propel_proto::api::BackendId::Gvisor,
            None => crate::vm::MICROVMS,
        }
    }

    fn boot(&self, spec: &VmSpec, note: &mut dyn FnMut(String)) -> Result<Box<dyn RunningVm>> {
        let g = match &self.gvisor {
            Some(rt) => Some(self.gvisor_run(rt, &spec.server_image)?),
            None => None,
        };
        let inst = self.boot_any(spec, GuestMode::Run, g, note)?;
        let handle = handle(&inst);
        Ok(Box::new(inst.into_vm(handle, spec.mem_mib)))
    }

    fn out_of_memory(&self) -> bool {
        self.noted.is_noted()
    }

    fn restore(&self, spec: &CloneSpec) -> Result<Box<dyn RunningVm>> {
        if self.gvisor.is_some() {
            return Err(PropelError::EnvUnsupported {
                message: "a gVisor sandbox isn't restored for a build".into(),
                remedy: None,
            });
        }
        let vm = self.in_any_slot(&spec.id, |slot| self.restore_in(spec, slot))?;
        Ok(Box::new(vm))
    }

    fn bake(
        &self,
        spec: &VmSpec,
        note: &mut dyn FnMut(String),
        during: &mut dyn FnMut(&VmHandle) -> Result<()>,
    ) -> Result<BakeReport> {
        if let Some(rt) = &self.gvisor {
            return self.gvisor_bake(rt, spec, note, during);
        }
        self.finish_bake(self.boot_any(spec, GuestMode::Bake, None, note)?, during)
    }
}

/// A VM with everything it holds: one booted here ([`HostVms::boot`]), or a server that ran until now
/// ([`crate::instance::host::Live::into_vm`]).
#[derive(Debug)]
pub(crate) struct HeldVm {
    pub(crate) handle: VmHandle,
    /// The control channel its boot opened, which stays open as long as it runs.
    pub(crate) _control: Option<Control>,
    pub(crate) held: Held,
    pub(crate) mem_mib: u32,
}

impl HeldVm {
    /// SIGKILLs and reaps the VM and releases everything it held.
    fn end(mut self) -> Exited {
        exited(self.held.vm_mut().stop())
    }

    /// What is reported when `what` failed with `e`.
    fn failure(&self, what: &str, e: PropelError) -> PropelError {
        failure(what, e, &self.handle.dir)
    }
}

/// `e`, which `what` failed with, and the logs of the VM in `dir`, which outlive it. That its memory couldn't
/// be served any more stays what it is, the whole reason ([`crate::vmm::Vm::memory_failure`]).
fn failure(what: &str, e: PropelError, dir: &Path) -> PropelError {
    match e {
        PropelError::RemoteFetchFailed { .. } | PropelError::GuestCrashed { .. } => e,
        e => boot_failure(format!("{what}: {}", e.bare_message()), dir, &[]),
    }
}

impl RunningVm for HeldVm {
    fn handle(&self) -> &VmHandle {
        &self.handle
    }

    fn pause(self: Box<Self>) -> Result<Box<dyn PausedVm>> {
        let t = Instant::now();
        if let Err(e) = self.held.vm().pause() {
            let e = self.failure("pause", e);
            self.end();
            return Err(e);
        }
        Ok(Box::new(HeldPaused {
            pause_ms: ms(t.elapsed()),
            vm: *self,
        }))
    }

    fn kill(self: Box<Self>) -> Result<Exited> {
        Ok(self.end())
    }

    fn lost(&self) -> Arc<AtomicBool> {
        self.held.vm().lost()
    }

    fn memory_failure(&self) -> Option<PropelError> {
        let vm = self.held.vm();
        vm.memory_failure().filter(|_| vm.running())
    }

    fn first(&self) -> Option<First> {
        self.held.vm().first()
    }
}

#[derive(Debug)]
struct HeldPaused {
    vm: HeldVm,
    pause_ms: f64,
}

impl PausedVm for HeldPaused {
    fn handle(&self) -> &VmHandle {
        &self.vm.handle
    }

    fn pause_ms(&self) -> f64 {
        self.pause_ms
    }

    fn snapshot_and_kill(
        self: Box<Self>,
        dst: &StagingDir,
        dumped: &mut dyn FnMut(),
    ) -> Result<(SnapshotFiles, Exited)> {
        let vm = self.vm;
        let created = vm.held.vm().snapshot(dst, vm.mem_mib);
        let created = created
            .inspect(|_| dumped())
            .map_err(|e| vm.failure("snapshot", e));
        let unloaded = vm.held.vm().unloaded();
        let dir = vm.handle.dir.clone();
        let ended = vm.end();
        let mut files = created?;
        // With the VM gone its memory is free again, for the file pages this takes.
        if let Some(u) = unloaded {
            let t = Instant::now();
            u.copy_into(&files.mem, dst.is_on_disk())
                .map_err(|e| failure("snapshot", e, &dir))?;
            files.never_loaded = u.bytes();
            files.create_ms += ms(t.elapsed());
        }
        Ok((files, ended))
    }

    fn kill(self: Box<Self>) -> Result<Exited> {
        Ok(self.vm.end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_that_cant_be_served_stays_the_reason_of_a_failed_dump() {
        let d = tempfile::tempdir().unwrap();
        let gone = PropelError::RemoteFetchFailed {
            message: "the store is gone".into(),
            chunk: Some(7),
        };
        assert_eq!(failure("snapshot", gone.clone(), d.path()), gone);
        let crashed = crate::vmm::guest_crashed("the UFFD handler failed".into(), vec!["a log".into()]);
        assert_eq!(failure("snapshot", crashed.clone(), d.path()), crashed);
        let e = failure("snapshot", PropelError::Internal("no room".into()), d.path());
        assert!(
            matches!(&e, PropelError::BootFailed { message, .. } if message == "snapshot: no room"),
            "{e:?}"
        );
    }

    #[test]
    fn a_snapshot_boot_is_not_forwarded_and_carries_its_readiness() {
        let fc = HostVms {
            program: "/fc".into(),
            kernel: "/k".into(),
            rootfs: "/r".into(),
            net: SlotNet::default(),
            instances: "/run/propel/instances".into(),
            cgroup: true,
            behind: None,
            gvisor: None,
            noted: Default::default(),
        };
        let spec = VmSpec {
            id: "bld-1".into(),
            server_image: "/img".into(),
            vcpus: 2,
            mem_mib: 2048,
            fast_boot: true,
            egress: propel_proto::guest::LaunchEgress::None,
            extra_ports: vec![8123],
            ready: Ready::Log(regex::Regex::new("x").unwrap()),
            ready_timeout: Duration::from_secs(300),
            fail_on_log: regex::RegexSet::new(["boom"]).unwrap(),
            started: Default::default(),
        };
        let b = fc.spec_with(&spec, GuestMode::Run, 7, None);
        assert_eq!(b.mode, GuestMode::Run);
        assert!(b.fast_boot);
        assert!(!b.forward);
        assert_eq!(b.slot, 7);
        assert_eq!(b.dir, PathBuf::from("/run/propel/instances/bld-1"));
        assert_eq!(b.ready_log.unwrap().as_str(), "x");
        assert_eq!(b.fail_on_log.patterns(), ["boom"]);
        assert_eq!(b.extra_ports, [8123]);
        let b = fc.spec_with(
            &VmSpec {
                ready: Ready::Slp,
                ..spec
            },
            GuestMode::Run,
            0,
            None,
        );
        assert!(b.ready_log.is_none());
    }
}
