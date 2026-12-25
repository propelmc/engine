//! A VM on macOS: a child process of its own ([`propel_vmhost`]) that runs the guest with Apple's
//! Hypervisor.framework and is its disks and its network too. It is started in the instance
//! directory with everything it needs to know, and ends with its standard input, so no VM outlives
//! the daemon.
//!
//! What a guest reads of its snapshot's memory comes from the file cache, which all of its clones
//! share. After a restart of the Mac it isn't there: then the daemon reads it ahead of them
//! ([`read_ahead`]).

use super::{API_TIMEOUT, LOAD_TIMEOUT, Place, Started, fresh_logs, restore_failure, snapshot_timeout};
use crate::behind::Running;
use crate::boot::{boot_failure, ms, stop_message, stop_requested};
use crate::fc::config::BootConfig;
use crate::fsx::RemoveOnDrop;
use crate::gvisor::GvisorBoot;
use crate::instance::{Drive, Reservation, SpawnSpec};
use crate::net::groups::{Backend, Program};
use crate::snapshots::hot::View;
use crate::vm::{SnapshotFiles, StagingDir};
use crate::{PropelError, Result};
use propel_proto::api::UffdStats;
use propel_proto::guest::{GAME_PORT, LaunchEgress, VSOCK_UDS, boot_cmdline};
use propel_vmhost::client::{Error, Host, Patience};
use propel_vmhost::wire::{self, Disk, Spec, Start};
use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// How long a program may be busy before it is told that somebody waits for its guest.
const HURRY_TIMEOUT: Duration = Duration::from_secs(1);

/// A VM. Dropped, its program is killed and reaped, and nothing of it is left.
#[derive(Debug)]
pub struct Vm {
    /// Its network group may have it too, for as long as its slot is taken ([`Vm::network`]).
    host: Arc<Network>,
    dir: PathBuf,
    /// The guest's ports, as [`Host::ports`] are in order.
    ports: Vec<u16>,
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.host.kill();
    }
}

/// A VM's program, which is its guest's network.
#[derive(Debug)]
struct Network {
    host: Host,
    /// Why its network group ended it, if it did.
    ended: OnceLock<String>,
}

impl std::ops::Deref for Network {
    type Target = Host;
    fn deref(&self) -> &Host {
        &self.host
    }
}

/// `all` as a VM's program is told of them: the instances' directories are beside its own, where it runs.
/// (Their full paths may be longer than a socket's can be.)
fn backends(all: &[Backend]) -> Vec<wire::Backend> {
    all.iter()
        .map(|b| wire::Backend {
            at: SocketAddrV4::new(b.service, GAME_PORT),
            vsock: Path::new("..").join(&b.instance).join(VSOCK_UDS),
        })
        .collect()
}

impl Program for Network {
    fn reach(&self, all: &[Backend]) -> Result<()> {
        // Whoever asks may be a server that is being stopped: this one's proxy is to hear of it all the same.
        let p = Patience {
            most: API_TIMEOUT,
            wanted: &|| true,
        };
        match self.link(backends(all), p) {
            Ok(()) | Err(Error::Ended(_)) => Ok(()),
            Err(e) => Err(PropelError::Internal(e.to_string())),
        }
    }

    fn end(&self, why: String) {
        // Said before anybody can see that it ended.
        let _ = self.ended.set(why);
        self.kill();
    }
}

impl Running for Network {
    fn end(&self) {
        self.kill();
    }

    fn hurry(&self) {
        let p = Patience {
            most: API_TIMEOUT,
            wanted: &|| true,
        };
        // One that is busy with a snapshot has nothing else to do any more.
        match self.host.hurry(HURRY_TIMEOUT, p) {
            Ok(()) | Err(Error::Ended(_) | Error::GaveUp) => {}
            Err(e) => crate::logln!("propel-engine serve: a base goes on in the background: {e}"),
        }
    }
}

fn disks(drives: &[Drive]) -> Vec<Disk> {
    let disk = |d: &Drive| Disk {
        path: d.path.clone(),
        read_only: d.read_only,
    };
    drives.iter().map(disk).collect()
}

fn no_gvisor() -> PropelError {
    PropelError::EnvUnsupported {
        message: "gVisor runs on Linux only".into(),
        remedy: None,
    }
}

fn patience(most: Duration) -> Patience<'static> {
    Patience {
        most,
        wanted: &|| !stop_requested(),
    }
}

/// `e` in the words of whoever waited for it.
fn message(e: &Error, what: &str) -> String {
    match e {
        Error::GaveUp if stop_requested() => stop_message(what),
        e => e.to_string(),
    }
}

impl Vm {
    /// Starts the program and waits until its guest runs. `started` hears its pid.
    fn start(
        p: &Place<'_>,
        start: Start,
        disks: Vec<Disk>,
        most: Duration,
        started: &mut dyn FnMut(u32),
        failed: &dyn Fn(&Error) -> PropelError,
    ) -> Result<(Vm, Started)> {
        let (log, _) = fresh_logs(p.dir)?;
        let mut c = Command::new(p.program);
        c.current_dir(p.dir).stderr(log);
        let spec = Spec {
            start,
            disks,
            ports: p.ports.to_vec(),
            egress: p.egress == LaunchEgress::Nat,
            behind: p.behind.is_some(),
        };
        let at = Instant::now();
        // Who holds the VM sees its end at once.
        let host = Host::start(c, &spec, patience(most), crate::bell::ring).map_err(|e| failed(&e))?;
        started(host.pid());
        let vm = Vm {
            host: Arc::new(Network {
                host,
                ended: OnceLock::new(),
            }),
            dir: p.dir.to_path_buf(),
            ports: p.ports.to_vec(),
        };
        if let Some(b) = p.behind {
            b.runs(vm.host.clone());
        }
        Ok((vm, Started::at_once(at)))
    }

    /// Boots `cfg`.
    pub fn boot(
        p: &Place<'_>,
        cfg: &BootConfig,
        gvisor: Option<&GvisorBoot>,
        started: &mut dyn FnMut(u32),
    ) -> Result<(Vm, Started)> {
        if gvisor.is_some() {
            return Err(no_gvisor());
        }
        let start = Start::Boot {
            kernel: cfg.kernel.clone(),
            // Pages of 2 MiB would make each clone's writes cost 2 MiB: they are 16 KiB here.
            cmdline: format!(
                "{} transparent_hugepage=madvise",
                boot_cmdline(cfg.mode, cfg.fast_boot)
            ),
            cpus: cfg.vcpus,
            mem_mib: cfg.mem_mib,
        };
        Vm::start(p, start, disks(&cfg.drives()), API_TIMEOUT, started, &|e| {
            boot_failure(message(e, "before the boot"), p.dir, &[])
        })
    }

    /// Restores `spec`, up to the point where its guest runs again.
    pub fn restore(p: &Place<'_>, spec: &SpawnSpec, started: &mut dyn FnMut(u32)) -> Result<(Vm, Started)> {
        if spec.gvisor.is_some() {
            return Err(no_gvisor());
        }
        if !spec.maps_hot() {
            return Err(PropelError::Internal(
                "a restore here maps its snapshot's memory file, and there is none".into(),
            ));
        }
        read_ahead(&spec.hot);
        let start = Start::Restore {
            vmstate: spec.vmstate.clone(),
            mem: spec.hot.clone(),
        };
        Vm::start(p, start, disks(&spec.drives), LOAD_TIMEOUT, started, &|e| {
            restore_failure(message(e, "during the snapshot load"), p.dir)
        })
    }

    /// Its program's name, for messages.
    pub fn name(&self) -> &'static str {
        "the VM host"
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn pid(&self) -> u32 {
        self.host.pid()
    }

    /// Where the host reaches the guest's `port`, past the forwarder: a port of the loopback that
    /// the VM's program listens on. Nowhere for one that wasn't in [`Place::ports`].
    pub fn direct(&self, port: u16) -> SocketAddr {
        self.ports
            .iter()
            .position(|p| *p == port)
            .and_then(|i| self.host.ports.get(i).copied())
            .unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
    }

    /// Its program, which is its guest's network.
    pub fn network(&self) -> Option<Arc<dyn Program>> {
        Some(self.host.clone())
    }

    /// There are none.
    pub fn cgroup(&self) -> Option<PathBuf> {
        None
    }

    pub fn running(&self) -> bool {
        self.host.ended().is_none()
    }

    /// Whether it was ended for want of memory: macOS doesn't say.
    pub fn out_of_memory(&self) -> bool {
        false
    }

    /// `None` while it runs, else how it ended.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        self.host.ended()
    }

    /// Never: its memory is a file's, which the kernel reads.
    pub fn failed(&self) -> Option<String> {
        None
    }

    /// Never set, as [`Vm::failed`].
    pub fn lost(&self) -> Arc<AtomicBool> {
        Arc::default()
    }

    /// That its network group ended it, and why.
    pub fn cause(&self) -> Option<PropelError> {
        let why = self.host.ended.get()?;
        Some(boot_failure(why.clone(), &self.dir, &[]))
    }

    /// Nothing to learn, as [`Vm::first`].
    pub fn settle(&self) {}

    /// No: it is all in a file.
    pub fn loads_over_network(&self) -> bool {
        false
    }

    /// None: a wake maps its whole memory file.
    pub fn first(&self) -> Option<crate::first::First> {
        None
    }

    /// Not counted: the kernel serves them.
    pub fn served(&self) -> Option<(u64, u64)> {
        None
    }

    /// None, as [`Vm::served`].
    pub fn stats(&self, _: Option<Instant>) -> Option<UffdStats> {
        None
    }

    /// Stops its CPUs, for good.
    pub fn pause(&self) -> Result<()> {
        self.host
            .pause(patience(API_TIMEOUT))
            .map_err(|e| PropelError::Internal(message(&e, "during the pause")))
    }

    /// Writes the paused VM's state and memory into `dst`.
    pub fn snapshot(&self, dst: &StagingDir, mem_mib: u32) -> Result<SnapshotFiles> {
        let t = Instant::now();
        self.host
            .snapshot(
                dst.vmstate(),
                dst.mem(),
                patience(snapshot_timeout(mem_mib, dst.is_on_disk())),
            )
            .map_err(|e| PropelError::Internal(message(&e, "during the snapshot")))?;
        Ok(SnapshotFiles {
            vmstate: dst.vmstate(),
            mem: dst.mem(),
            pages_meta: None,
            create_ms: ms(t.elapsed()),
            never_loaded: 0,
        })
    }

    /// Nothing: its dump is whole.
    pub fn unloaded(&self) -> Option<crate::uffd::unloaded::Unloaded> {
        None
    }

    /// SIGKILLs and reaps it; how it ended.
    pub fn stop(&mut self) -> Option<ExitStatus> {
        self.host.kill()
    }
}

// ---- the program ------------------------------------------------------------------------------

/// The program that runs this daemon's VMs, of `program`, the daemon's own: a copy of it in `run` (one
/// that takes no room), so that no VM is of another version when Propel is upgraded meanwhile. A build
/// that wasn't signed to run VMs is, here.
///
/// macOS looks a program it hasn't seen over before it first runs, for a third of a second: a copy an
/// earlier daemon made of the same program stays, and a new one is run once in the background rather
/// than by the first server.
pub fn settle(program: &Path, run: &Path) -> Result<PathBuf> {
    let to = run.join(crate::store::data::VM_HOST);
    let of = std::fs::metadata(program).map_err(|e| PropelError::io("read", program, e))?;
    let of = changed(&of);
    // Signed, or it wouldn't be in place.
    if std::fs::metadata(&to).is_ok_and(|m| m.modified().ok() == of) {
        return Ok(to);
    }
    std::fs::create_dir_all(run).map_err(|e| PropelError::io("create", run, e))?;
    let new = crate::fsx::temp_sibling(&to);
    let unfinished = RemoveOnDrop::new(&new);
    std::fs::copy(program, &new).map_err(|e| PropelError::io("copy", program, e))?;
    if !signed(&new)? {
        // By a name that is swept should this be cut short.
        sign(&new, &crate::fsx::temp_sibling(&to))?;
    }
    // On the disk before it bears its name and time: nothing looks at what is in it again.
    std::fs::File::open(&new)
        .and_then(|f| {
            of.map_or(Ok(()), |of| f.set_modified(of))?;
            crate::fsx::fsync(&f)
        })
        .map_err(|e| PropelError::io("write", &new, e))?;
    std::fs::rename(&new, &to).map_err(|e| PropelError::io("rename", &new, e))?;
    unfinished.disarm();
    let first = to.clone();
    let _ = std::thread::Builder::new()
        .name("vm-host-first".into())
        .spawn(move || {
            // Told nothing, it ends at once.
            let _ = Command::new(first)
                .args([propel_vmhost::COMMAND, &std::process::id().to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        });
    Ok(to)
}

/// When a file was last written, replaced or renamed: a program's copy bears it as the time it was
/// modified, which says what it is a copy of. The system alone sets it, where an archive's program
/// says itself when it was modified.
fn changed(m: &std::fs::Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let secs = u64::try_from(m.ctime()).ok()?;
    let nanos = u32::try_from(m.ctime_nsec()).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
}

const CODESIGN: &str = "/usr/bin/codesign";

/// Whether macOS lets `program` run VMs.
fn signed(program: &Path) -> Result<bool> {
    let out = Command::new(CODESIGN)
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(program)
        .output()
        .map_err(|e| PropelError::io("run", Path::new(CODESIGN), e))?;
    // One that isn't signed at all is an error of its own.
    Ok(String::from_utf8_lossy(&out.stdout).contains(propel_vmhost::ENTITLEMENT))
}

/// Signs `program` to run VMs. `scratch` is a file for it to write meanwhile.
fn sign(program: &Path, scratch: &Path) -> Result<()> {
    let _done_with = RemoveOnDrop::new(scratch);
    std::fs::write(scratch, propel_vmhost::ENTITLEMENTS).map_err(|e| PropelError::io("write", scratch, e))?;
    let args = [
        "--force".into(),
        "--sign".into(),
        "-".into(),
        "--entitlements".into(),
        scratch.display().to_string(),
        program.display().to_string(),
    ];
    crate::tool::run(Path::new(CODESIGN), &args, &[0]).map(drop)
}

// ---- the memory file ahead of its guests ------------------------------------------------------

/// A memory file is read in pieces of this many bytes, by this many threads.
const READ_PIECE: u64 = 4 << 20;
const READ_THREADS: usize = 8;

/// Reads the memory file `hot` in parallel unless a good part of it is in the file cache, while a VM
/// starts from it: page by page, as the guest asks, takes four times as long. One reader per file.
fn read_ahead(hot: &Path) {
    static READING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    let reading = || READING.lock().unwrap_or_else(|p| p.into_inner());
    if !reading().insert(hot.to_path_buf()) {
        return;
    }
    let path = hot.to_path_buf();
    let read = std::thread::Builder::new()
        .name("read-ahead".into())
        .spawn(move || {
            // What can't be read shows when the guest needs it.
            if let Ok(f) = std::fs::File::open(&path)
                && let Ok(m) = f.metadata()
            {
                read_pieces(&f, &uncached(&f, m.len()));
            }
            reading().remove(&path);
        });
    if read.is_err() {
        reading().remove(hot);
    }
}

fn read_pieces(f: &std::fs::File, pieces: &[(u64, u64)]) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..READ_THREADS.min(pieces.len()) {
            s.spawn(|| {
                let mut buf = vec![0; READ_PIECE as usize];
                while let Some(&(at, n)) = pieces.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let _ = f.read_at(&mut buf[..n as usize], at);
                }
            });
        }
    });
}

/// The data of a memory file of `len` bytes, as pieces to read (`(offset, length)`); none when a
/// quarter of it is in the file cache: a server uses about half, so what its clones use stays above.
fn uncached(f: &std::fs::File, len: u64) -> Vec<(u64, u64)> {
    let pieces: Vec<(u64, u64)> = crate::snapshots::hot::data_extents(f, len)
        .into_iter()
        .flat_map(|(a, b)| {
            (a..b)
                .step_by(READ_PIECE as usize)
                .map(move |at| (at, READ_PIECE.min(b - at)))
        })
        .collect();
    let middles = pieces.iter().map(|(at, n)| at + n / 2);
    if in_cache(f, len, middles) * 4 >= pieces.len() {
        return Vec::new();
    }
    pieces
}

/// How many of the bytes `at` offsets of the file `f` of `len` bytes are in the file cache.
fn in_cache(f: &std::fs::File, len: u64, at: impl Iterator<Item = u64>) -> usize {
    let Some(all) = usize::try_from(len).ok().and_then(|len| View::map(f, len).ok()) else {
        return 0;
    };
    // SAFETY: a number of the system's.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    at.filter_map(|at| all.slice().get(at as usize / page * page..))
        .filter(|from| !from.is_empty())
        .filter(|from| {
            let mut there: libc::c_char = 0;
            // SAFETY: asks about one mapped page, which isn't read.
            unsafe { libc::mincore(from.as_ptr().cast(), 1, &raw mut there) == 0 && there & 1 != 0 }
        })
        .count()
}

// ---- what a previous daemon left --------------------------------------------------------------

/// Every VM of a previous daemon that still runs in a directory under `root`: one ends as it sees
/// its daemon gone, which takes it a moment.
fn strays(root: &Path) -> Vec<u32> {
    let Ok(root) = std::fs::canonicalize(root) else {
        return Vec::new();
    };
    let me = std::process::id();
    pids()
        .into_iter()
        .filter(|&p| p != me && cwd_of(p).is_some_and(|d| d.starts_with(&root)) && is_vm_host(p))
        .collect()
}

fn pids() -> Vec<u32> {
    // SAFETY: asks for the number of processes.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Some more may have started since.
    let mut v = vec![0 as libc::pid_t; usize::try_from(n).unwrap_or(0) + 64];
    let bytes = libc::c_int::try_from(std::mem::size_of_val(v.as_slice())).unwrap_or(libc::c_int::MAX);
    // SAFETY: a live buffer of `bytes` bytes.
    let n = unsafe { libc::proc_listallpids(v.as_mut_ptr().cast(), bytes) };
    v.truncate(usize::try_from(n).unwrap_or(0));
    v.into_iter().filter_map(|p| u32::try_from(p).ok()).collect()
}

/// Whether `pid` was started as a VM host: the second of its arguments says so.
fn is_vm_host(pid: u32) -> bool {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid.cast_signed()];
    // Arguments and environment, as long as both may be: with less room there is no answer.
    let mut b = vec![0u8; arg_max()];
    let mut n = b.len();
    // SAFETY: three numbers, and a live buffer of `n` bytes.
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            b.as_mut_ptr().cast(),
            &raw mut n,
            std::ptr::null_mut(),
            0,
        )
    };
    // How many arguments, the program's path, zeroes, then the arguments, each with its zero.
    let args = b.get(4..n).filter(|_| r == 0).unwrap_or_default();
    let mut words = args.split(|c| *c == 0).filter(|w| !w.is_empty());
    words.nth(2) == Some(propel_vmhost::COMMAND.as_bytes())
}

/// The most bytes a process's arguments and environment take together.
fn arg_max() -> usize {
    let (mut most, mut n): (libc::c_int, _) = (0, size_of::<libc::c_int>());
    // SAFETY: a name, and a number of `n` bytes.
    let r = unsafe {
        libc::sysctlbyname(
            c"kern.argmax".as_ptr(),
            (&raw mut most).cast(),
            &raw mut n,
            std::ptr::null_mut(),
            0,
        )
    };
    usize::try_from(most)
        .ok()
        .filter(|n| r == 0 && *n > 0)
        .unwrap_or(1 << 20)
}

/// The working directory of `pid`, if this user may see it.
fn cwd_of(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut i = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = libc::c_int::try_from(size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: a live buffer of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid.cast_signed(),
            libc::PROC_PIDVNODEPATHINFO,
            0,
            i.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: filled by the call above; any bytes are one.
    let i = unsafe { i.assume_init() };
    let path = i.pvi_cdir.vip_path.as_flattened();
    // SAFETY: chars are bytes.
    let path = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), path.len()) };
    let end = path.iter().position(|c| *c == 0)?;
    (end > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&path[..end])))
}

/// Whether a VM of a previous daemon still runs in a directory under `instances`.
pub fn any_left(instances: &Path) -> bool {
    !strays(instances).is_empty()
}

/// Nothing: a VM is only known by its directory ([`end_strays`]).
pub fn end_known() -> u32 {
    0
}

/// Kills every VM running in a directory under `instances`; how many that were.
pub fn end_strays(instances: &Path) -> u32 {
    let all = strays(instances);
    for &p in &all {
        // SAFETY: SIGKILL to a VM host running in an instance directory.
        unsafe { libc::kill(p.cast_signed(), libc::SIGKILL) };
    }
    u32::try_from(all.len()).unwrap_or(u32::MAX)
}

/// Kills what instance dir `dir`, whose owner died, still runs; how many processes that were.
pub fn end_of(dir: &Path, _: Option<u32>) -> u32 {
    end_strays(dir)
}

/// Not asked for: an admission never waits for RAM here ([`crate::hugepool::PoolSys`]).
pub fn consumed(_: &Reservation) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemons_vms_run_a_signed_copy_of_it() {
        let d = tempfile::tempdir().unwrap();
        let (own, run) = (d.path().join("propel-engine"), d.path().join("run"));
        std::fs::copy("/bin/cat", &own).unwrap();
        assert!(!signed(&own).unwrap());
        let vm = settle(&own, &run).unwrap();
        assert_eq!(vm, run.join("vm-host"));
        assert!(signed(&vm).unwrap() && !signed(&own).unwrap());
        let right = format!("<key>{}</key>", propel_vmhost::ENTITLEMENT);
        assert!(propel_vmhost::ENTITLEMENTS.contains(&right));
        // Another daemon's, already signed: as it is.
        let again = settle(&vm, &d.path().join("other")).unwrap();
        assert_eq!(std::fs::read(&again).unwrap(), std::fs::read(&vm).unwrap());
        // The next daemon of the same program keeps the copy, which macOS has seen by then.
        let made = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
        let before = made(&again);
        assert_eq!(settle(&vm, &d.path().join("other")).unwrap(), again);
        assert_eq!(made(&again), before);
        // One put in its place isn't the same, though it says it is as old and is as long.
        let old = std::fs::metadata(&vm).unwrap().modified().unwrap();
        std::fs::copy(&vm, d.path().join("new")).unwrap();
        let new = std::fs::File::open(d.path().join("new")).unwrap();
        new.set_modified(old).unwrap();
        std::fs::rename(d.path().join("new"), &vm).unwrap();
        settle(&vm, &d.path().join("other")).unwrap();
        assert_ne!(made(&again), before);
        // A failure leaves what was there, and nothing else.
        assert!(settle(&d.path().join("none"), &run).is_err());
        let left: Vec<_> = std::fs::read_dir(&run)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["vm-host"]);
    }

    #[test]
    fn a_vm_that_its_group_ended_says_why() {
        let d = tempfile::tempdir().unwrap();
        let mut c = Command::new("sh");
        c.args(["-c", r#"read s; echo '{"ready":{"ports":[]}}'; exec sleep 60"#]);
        let spec = Spec {
            start: Start::Restore {
                vmstate: "v".into(),
                mem: "m".into(),
            },
            disks: vec![],
            ports: vec![],
            egress: false,
            behind: false,
        };
        let host = Host::start(c, &spec, patience(API_TIMEOUT), || ()).unwrap();
        let mut vm = Vm {
            host: Arc::new(Network {
                host,
                ended: OnceLock::new(),
            }),
            dir: d.path().into(),
            ports: vec![],
        };
        assert!(vm.running() && vm.cause().is_none());
        let group = vm.network().unwrap();
        group.end("it hung".into());
        assert!(vm.exited().is_some());
        let e = vm.cause().unwrap();
        assert!(e.to_string().contains("it hung"), "{e}");
        // Nobody has to tell it anything any more.
        group.reach(&[]).unwrap();
    }

    #[test]
    fn a_memory_file_is_read_ahead_only_while_it_is_not_cached() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("mem");
        let len = 5 * READ_PIECE;
        let f = std::fs::File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&p)
            .unwrap();
        f.set_len(len).unwrap();
        assert_eq!(in_cache(&f, 0, [0].into_iter()), 0, "an empty file");
        // Just written, so all of it is cached.
        f.write_all_at(&vec![1; len as usize], 0).unwrap();
        assert_eq!(in_cache(&f, len, [0, len - 1, len].into_iter()), 2);
        assert_eq!(uncached(&f, len), []);
        // Pieces that don't fit the file or can't be read are no one's trouble.
        read_pieces(&f, &[(0, READ_PIECE), (len, 5)]);
        read_ahead(&d.path().join("none"));
        read_ahead(&p);
    }

    /// This test, started again and told `vm-host`, stands in for one. (An Apple program wouldn't do: macOS
    /// tells nobody its environment.)
    #[test]
    fn a_vm_host_in_an_instance_dir_is_found_and_ended() {
        const STAND_IN: &str = "PROPEL_TEST_VM_HOST_STAND_IN";
        if std::env::var_os(STAND_IN).is_some() {
            std::io::Write::write_all(&mut std::io::stdout(), b"up\n").unwrap();
            let _ = std::io::stdin().read_line(&mut String::new());
            return;
        }
        use std::io::BufRead as _;
        let me = std::env::current_exe().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let d = tempfile::tempdir().unwrap();
        let start = |dir: &str, arg: &str| {
            let dir = d.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let mut c = Command::new(&me)
                // To the test harness only another name of a test to run.
                .args([arg, &name, "--exact", "--nocapture"])
                .current_dir(&dir)
                .env(STAND_IN, "1")
                // As long as some shells' and CI jobs' are.
                .env("PROPEL_TEST_LONG", "x".repeat(200 << 10))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut said = std::io::BufReader::new(c.stdout.take().unwrap()).lines();
            assert!(said.any(|l| l.unwrap().contains("up")));
            (dir, c)
        };
        let (a, mut one) = start("a", propel_vmhost::COMMAND);
        let (b, mut other) = start("b", "other");
        assert_eq!(cwd_of(one.id()), std::fs::canonicalize(&a).ok());
        assert_eq!(strays(d.path()), [one.id()]);
        assert!(any_left(&a) && !any_left(&b) && !any_left(&d.path().join("none")));
        assert_eq!((end_of(&b, None), end_strays(d.path())), (0, 1));
        assert!(!one.wait().unwrap().success());
        assert!(!any_left(d.path()));
        other.kill().unwrap();
        other.wait().unwrap();
        assert_eq!(cwd_of(u32::MAX >> 1), None);
        assert!(!is_vm_host(std::process::id()));
    }
}
