//! `propel-engine setup` host integration on Linux (spec §5.1): the `propel` group, KVM's
//! ignored-MSR reports off (now and on every later module load), the KVM udev rule (`--ci`), and
//! the systemd service + socket units. Every step compares before it writes and runs its reload
//! command only on a change, so a second `setup` touches nothing.
//!
//! Root never runs a binary a user can replace: the service's `ExecStart` names the binary setup
//! ran as only when it is a root-owned file, writable by root alone, directly in a root-owned
//! system directory ([`TRUSTED_BIN_DIRS`], [`trusted_exe`]); otherwise ([`daemon_exe`]) setup
//! installs a root-owned `0755` copy in [`LIB_DIR`] (temp + rename) and the unit runs that.
//! [`LIB_DIR`] is Propel's alone: it holds that one copy (every other file in it goes), and
//! [`remove`] removes it with everything in it.
//!
//! A new unit or a new binary reaches a running daemon only on a restart, which ends its
//! instances: setup restarts it — on a changed unit or copy, or whenever it runs another build
//! than setup's ([`IntegrateOptions::daemon`]) — only when it has no work, and otherwise reports
//! the restart pending ([`SystemReport::restart_pending`]), again on every run until it is done.
//!
//! [`remove`] is `propel-engine uninstall`: every unit, rule, option and copy this module installs,
//! taken out again, and with `--purge` the daemon's own directories ([`STATE_DIR`],
//! [`RUNTIME_DIR`], what the unit's `StateDirectory=` and `RuntimeDirectory=` name), never one a
//! caller's environment points at. A purge unmounts only the daemon's own mounts (source
//! `propel`, and a crashed gVisor sandbox's `null-netns`) strictly inside them, then hands back
//! the hugepages the daemon grew (the hot tier's files held them at its stop), and refuses
//! (before anything is stopped) a directory that is itself a mount point or a symlink, one with
//! anything else mounted inside it (by its path or its resolved one), or a host whose mount
//! table can't be read: it never descends into storage that isn't Propel's.
//!
//! Paths are rooted at [`SystemPaths::sysroot`] (`/` for real) — the binary setup runs as too
//! ([`SystemPaths::host`]) — and commands go through [`Runner`], so the whole flow is tested
//! against a temp dir and a recording runner. A unit names its binary as a Unix path on every
//! host the client builds for (a Windows test reads `/usr/local/bin/propel-engine` the same way).

use crate::PropelError;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const GROUP: &str = "propel";
/// The daemon's API socket (the socket unit listens there), in [`RUNTIME_DIR`].
pub const DAEMON_SOCKET: &str = "/run/propel/propel.sock";
/// The daemon's state: snapshots, images, volumes, its API token. The service unit's
/// `StateDirectory=` names it, and `uninstall --purge` removes it.
pub const STATE_DIR: &str = "var/lib/propel";
/// The daemon's runtime directory: its socket, the hot tier's mounts, staging. The service
/// unit's `RuntimeDirectory=` names it, and `uninstall --purge` removes it.
pub const RUNTIME_DIR: &str = "run/propel";
pub const UDEV_RULE_PATH: &str = "etc/udev/rules.d/99-propel-kvm.rules";
pub const SERVICE_PATH: &str = "etc/systemd/system/propel.service";
pub const SOCKET_PATH: &str = "etc/systemd/system/propel.socket";
pub const SERVICE_UNIT: &str = "propel.service";
pub const SOCKET_UNIT: &str = "propel.socket";
/// The link `systemctl enable propel.socket` makes.
pub const SOCKET_WANTS_PATH: &str = "etc/systemd/system/sockets.target.wants/propel.socket";
/// The link `systemctl enable propel.service` makes (a WSL2 distro starts its daemon at boot).
pub const SERVICE_WANTS_PATH: &str = "etc/systemd/system/multi-user.target.wants/propel.service";
/// The service's drop-ins (a WSL2 distro's idle timeout, an operator's flags).
pub const SERVICE_DROPINS_PATH: &str = "etc/systemd/system/propel.service.d";
/// Where setup keeps the root-owned copy of a binary it ran as from anywhere else.
pub const LIB_DIR: &str = "usr/local/lib/propel";
/// The root-owned system directories whose binaries the service may run as they are.
pub const TRUSTED_BIN_DIRS: [&str; 3] = ["/usr/local/bin", "/usr/local/lib/propel", "/usr/bin"];

/// The standard hosted-runner rule: `/dev/kvm` usable by every user (CI only).
pub const UDEV_RULE: &str = "# Installed by `propel-engine setup --ci`: let every user open /dev/kvm on this CI runner.\n\
KERNEL==\"kvm\", GROUP=\"kvm\", MODE=\"0666\", OPTIONS+=\"static_node=kvm\"\n";

/// KVM's "Unhandled WRMSR" reports. On a nested host every restore logs two at KERN_ERR, which
/// reach the framebuffer console; once it fills, each line scrolls the whole screen on the host
/// CPU and adds 30–45 ms to every restore.
pub const KVM_REPORT_IGNORED_MSRS: &str = "sys/module/kvm/parameters/report_ignored_msrs";
/// Keeps the reports off across reboots and kvm module reloads.
pub const KVM_MODPROBE_PATH: &str = "etc/modprobe.d/propel-kvm.conf";
pub const KVM_MODPROBE_CONF: &str = "# Installed by `propel-engine setup`: KVM's ignored-MSR reports slow restores once they fill the console.\n\
options kvm report_ignored_msrs=0\n";

/// The socket unit: the API socket, reachable by the `propel` group.
pub fn socket_unit() -> String {
    format!(
        "\
# Installed by `propel-engine setup`.
[Unit]
Description=Propel daemon API socket

[Socket]
ListenStream={DAEMON_SOCKET}
SocketUser=root
SocketGroup={GROUP}
SocketMode=0660
DirectoryMode=0755

[Install]
WantedBy=sockets.target
"
    )
}

/// How long systemd lets the daemon stop (`TimeoutStopSec`) before it kills the whole unit.
/// A stop saves every volume-backed world first (a flush can take its full budget, then the
/// control call's), so this stays above the daemon's worst-case shutdown; a test in the
/// supervisor holds the two together.
pub const STOP_TIMEOUT_SECS: u64 = 100;

/// The service unit for the daemon at `exe` (spec §3.2: delegated cgroup, `KillMode=mixed`,
/// a [`STOP_TIMEOUT_SECS`] stop timeout, which the daemon may extend to save checkpoints:
/// [`crate::daemon::ending`]). systemd gives each of its mounts a unit too, and at the end of the machine
/// would unmount one that isn't in use while the daemon still reads what is there: so it comes after them,
/// which orders their ends the other way round. `force_gvisor` (`setup --backend gvisor`) runs
/// `serve --backend gvisor`.
pub fn service_unit(exe: &Path, force_gvisor: bool) -> String {
    format!(
        "\
# Installed by `propel-engine setup`.
[Unit]
Description=Propel microVM daemon
Requires=propel.socket
After=propel.socket network-online.target {mounts}

[Service]
Type=simple
ExecStart={} serve{}
Delegate=yes
KillMode=mixed
TimeoutStopSec={STOP_TIMEOUT_SECS}
NotifyAccess=main
LimitNOFILE=65536
Restart=on-failure
StateDirectory={state}
RuntimeDirectory={runtime}
RuntimeDirectoryPreserve=yes

[Install]
WantedBy=multi-user.target
",
        exe.display(),
        if force_gvisor { " --backend gvisor" } else { "" },
        mounts = ["shm", "hugetlbfs", "dump"]
            .map(|m| format!("{}-{m}.mount", RUNTIME_DIR.replace('/', "-")))
            .join(" "),
        // systemd names them relative to `/var/lib` and `/run`.
        state = STATE_DIR.trim_start_matches("var/lib/"),
        runtime = RUNTIME_DIR.trim_start_matches("run/"),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Unchanged,
    Created,
    Updated,
}

impl Change {
    pub fn changed(self) -> bool {
        self != Change::Unchanged
    }
}

/// Runs a host command.
pub trait Runner {
    fn run(&self, argv: &[&str]) -> crate::Result<()>;
    /// [`Runner::run`], answering with the command's standard output. A runner that captures
    /// nothing (a test's) answers with none.
    fn output(&self, argv: &[&str]) -> crate::Result<String> {
        self.run(argv).map(|()| String::new())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RealRunner;

/// A [`Runner`] for testing command plans: records every command line and fails those
/// containing any of `fail`.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct RecordingRunner {
    pub log: std::cell::RefCell<Vec<String>>,
    pub fail: Vec<&'static str>,
}

#[cfg(test)]
impl RecordingRunner {
    pub fn failing(fail: &[&'static str]) -> Self {
        RecordingRunner {
            log: Default::default(),
            fail: fail.to_vec(),
        }
    }

    pub fn lines(&self) -> Vec<String> {
        self.log.borrow().clone()
    }
}

#[cfg(test)]
impl Runner for RecordingRunner {
    fn run(&self, argv: &[&str]) -> crate::Result<()> {
        let line = argv.join(" ");
        self.log.borrow_mut().push(line.clone());
        if self.fail.iter().any(|f| line.contains(f)) {
            Err(PropelError::Internal(format!("{line} failed")))
        } else {
            Ok(())
        }
    }
}

impl Runner for RealRunner {
    fn run(&self, argv: &[&str]) -> crate::Result<()> {
        self.output(argv).map(drop)
    }

    fn output(&self, argv: &[&str]) -> crate::Result<String> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| PropelError::internal("an empty command line"))?;
        let out = Command::new(prog)
            .args(args)
            .output()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => PropelError::EnvUnsupported {
                    message: format!("`{prog}` is not installed"),
                    remedy: Some(format!(
                        "install the package that provides `{prog}` (Propel needs shadow-utils, udev, systemd, iproute2 and iptables)"
                    )),
                },
                _ => PropelError::Internal(format!("run {prog}: {e}")),
            })?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(PropelError::Internal(format!(
                "{} failed ({}): {}",
                argv.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPaths {
    pub sysroot: PathBuf,
}

impl Default for SystemPaths {
    fn default() -> Self {
        SystemPaths {
            sysroot: PathBuf::from("/"),
        }
    }
}

impl SystemPaths {
    pub fn path(&self, rel: &str) -> PathBuf {
        self.sysroot.join(rel)
    }

    /// Host path `p` (absolute, as a unit names it) under the sysroot.
    pub fn host(&self, p: &Path) -> PathBuf {
        self.sysroot.join(p.strip_prefix("/").unwrap_or(p))
    }

    /// The owner `(uid, gid)` of what only root may change: root's on the host; a test
    /// sysroot's own owner (a test can't make root's files).
    #[cfg(unix)]
    pub fn root_owner(&self) -> (u32, u32) {
        use std::os::unix::fs::MetadataExt;
        if self.sysroot == Path::new("/") {
            return (0, 0);
        }
        std::fs::metadata(&self.sysroot).map_or((0, 0), |m| (m.uid(), m.gid()))
    }
}

/// Whether `p` is an absolute Unix path of plain components (no prefix, empty, `.` or `..`
/// component, no `\`), as a unit's `ExecStart` must name a binary — read from its text, the
/// same on every host the client builds for.
pub fn plain_unix_path(p: &Path) -> bool {
    p.to_str().and_then(|s| s.strip_prefix('/')).is_some_and(|rest| {
        rest.split('/')
            .all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains('\\'))
    })
}

#[derive(Clone, Copy)]
pub struct IntegrateOptions<'a> {
    pub ci: bool,
    /// The `propel-engine` binary setup runs as (a host path, read under the sysroot): the service
    /// runs it, or its root-owned copy ([`daemon_exe`]). Absolute and canonical.
    pub exe: &'a Path,
    /// `$SUDO_USER`: added to the `propel` group so it can reach the daemon socket.
    pub member: Option<&'a str>,
    /// `setup --backend gvisor`: the unit's `serve` keeps that choice even where KVM works.
    pub force_gvisor: bool,
    /// The build of `exe` (`Health.build_id`): a daemon running another one is restarted onto
    /// it, whichever setup run copied it.
    pub build_id: &'a str,
    /// The running daemon, asked (never woken) once per run: whether it runs this build, and
    /// whether it has work a restart would end — then it is left running
    /// ([`SystemReport::restart_pending`]).
    pub daemon: &'a dyn Fn() -> RunningDaemon,
}

/// What setup knows of the running daemon ([`IntegrateOptions::daemon`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunningDaemon {
    /// Nothing runs (a socket that would start it on the next request included).
    Stopped,
    /// It answered `/v1/health`: its build, and whether it has work (`Health.busy`).
    Running { build_id: String, busy: bool },
    /// It couldn't be asked: as good as busy, never restarted.
    Unknown,
}

impl std::fmt::Debug for IntegrateOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntegrateOptions")
            .field("ci", &self.ci)
            .field("exe", &self.exe)
            .field("member", &self.member)
            .field("force_gvisor", &self.force_gvisor)
            .field("build_id", &self.build_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemReport {
    pub group: Change,
    /// A user newly added to the `propel` group.
    pub member_added: Option<String>,
    /// `None` without `--ci`.
    pub udev_rule: Option<Change>,
    /// Ignored-MSR reports turned off: `None` when this kernel's KVM has no such parameter (the
    /// module isn't loaded, or KVM isn't x86).
    #[serde(default)]
    pub kvm_msr_reports: Option<MsrReports>,
    pub units: Change,
    /// `propel.socket` was enabled and started by this run.
    #[serde(default)]
    pub socket_started: bool,
    /// What the service's `ExecStart` runs: the binary setup ran as, or its root-owned copy.
    #[serde(default)]
    pub daemon_exe: PathBuf,
    /// The root-owned copy in [`LIB_DIR`]; `None` when setup ran from a system directory.
    #[serde(default)]
    pub daemon_copy: Option<Change>,
    /// The running daemon still runs the previous unit or another build: it is busy (or couldn't
    /// be asked), so it picks up this setup's on its next restart (`sudo systemctl restart
    /// propel.service` once idle). Reported by every setup until then.
    #[serde(default)]
    pub restart_pending: bool,
}

/// KVM's ignored-MSR reports, turned off for the running module and for every later load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsrReports {
    /// The live module parameter.
    pub runtime: Change,
    /// [`KVM_MODPROBE_PATH`].
    pub persisted: Change,
}

impl MsrReports {
    pub fn changed(self) -> bool {
        self.runtime.changed() || self.persisted.changed()
    }
}

impl SystemReport {
    pub fn changed(&self) -> bool {
        self.socket_started
            || self.group.changed()
            || self.member_added.is_some()
            || self.udev_rule.is_some_and(Change::changed)
            || self.kvm_msr_reports.is_some_and(MsrReports::changed)
            || self.units.changed()
            || self.daemon_copy.is_some_and(Change::changed)
    }
}

/// Whether root may run `exe` where it is: a [`plain_unix_path`] directly in one of
/// [`TRUSTED_BIN_DIRS`], a regular file in a directory that only root can change ([`root_only`]).
pub fn trusted_exe(paths: &SystemPaths, exe: &Path) -> bool {
    let Some(dir) = exe.parent().filter(|_| plain_unix_path(exe)) else {
        return false;
    };
    TRUSTED_BIN_DIRS.iter().any(|t| dir == Path::new(t))
        && root_only(paths, &paths.host(exe), false)
        && root_only(paths, &paths.host(dir), true)
}

/// Whether `p` (under the sysroot) is a regular file (`dir`: a directory), not a symlink, that
/// only root can change: [`root_only_bits`]. Elsewhere than Unix only its kind is checked.
fn root_only(paths: &SystemPaths, p: &Path, dir: bool) -> bool {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return false;
    };
    if (dir && !m.is_dir()) || (!dir && !m.is_file()) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        root_only_bits(m.uid(), m.mode(), paths.root_owner().0)
    }
    #[cfg(not(unix))]
    {
        let _ = paths;
        true
    }
}

/// Owned by `root` (the uid) and neither group- nor world-writable.
pub fn root_only_bits(uid: u32, mode: u32, root: u32) -> bool {
    uid == root && mode & 0o022 == 0
}

/// The binary the service runs for `exe` (as the unit names it), and its copy's change:
/// `exe` itself when [`trusted_exe`], else `/usr/local/lib/propel/<its name>`, written (root's,
/// `0755`, temp + rename) unless it already holds exactly `exe`'s bytes with that mode and owner.
/// [`LIB_DIR`] is made (or repaired to) a root-owned `0755` directory first.
pub fn daemon_exe(paths: &SystemPaths, exe: &Path) -> crate::Result<(PathBuf, Option<Change>)> {
    if trusted_exe(paths, exe) {
        return Ok((exe.to_path_buf(), None));
    }
    let name = exe.file_name().filter(|_| plain_unix_path(exe)).ok_or_else(|| {
        PropelError::InvalidArgument(format!("{}: not an absolute path to a binary", exe.display()))
    })?;
    let unit_path = PathBuf::from(format!("/{LIB_DIR}/{}", name.to_string_lossy()));
    let src = paths.host(exe);
    let bytes = std::fs::read(&src).map_err(|e| PropelError::io("read", &src, e))?;
    let copy = lib_dir(paths)?.join(name);
    let change = match std::fs::symlink_metadata(&copy) {
        // The size first: a new build is told without reading the old copy.
        Ok(m)
            if m.is_file()
                && root_exe(paths, &m)
                && m.len() == bytes.len() as u64
                && std::fs::read(&copy).is_ok_and(|b| b == bytes) =>
        {
            return Ok((unit_path, Some(Change::Unchanged)));
        }
        Ok(_) => Change::Updated,
        Err(_) => Change::Created,
    };
    crate::fsx::write_atomic(&copy, &bytes, 0o755)?;
    root_own(paths, &copy)?;
    Ok((unit_path, Some(change)))
}

/// [`LIB_DIR`] under the sysroot, created if it isn't there and repaired to a root-owned `0755`
/// directory; refused when it is anything but a directory (a symlink included).
fn lib_dir(paths: &SystemPaths) -> crate::Result<PathBuf> {
    let dir = paths.path(LIB_DIR);
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => {
            if !root_exe(paths, &m) {
                crate::fsx::chmod(&dir, 0o755)?;
                root_own(paths, &dir)?;
            }
        }
        Ok(_) => {
            return Err(PropelError::EnvUnsupported {
                message: format!(
                    "/{LIB_DIR} is not a directory: Propel keeps the root-owned copy of the daemon's binary there"
                ),
                remedy: Some(format!(
                    "remove /{LIB_DIR}, then `sudo propel-engine setup` again"
                )),
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
            crate::fsx::chmod(&dir, 0o755)?;
            root_own(paths, &dir)?;
        }
        Err(e) => return Err(PropelError::io("stat", &dir, e)),
    }
    Ok(dir)
}

/// `chown -h` to [`SystemPaths::root_owner`] (Unix).
fn root_own(paths: &SystemPaths, p: &Path) -> crate::Result<()> {
    #[cfg(unix)]
    {
        let (uid, gid) = paths.root_owner();
        crate::fsx::lchown(p, Some(uid), Some(gid)).map_err(|e| PropelError::io("chown", p, e))
    }
    #[cfg(not(unix))]
    {
        let _ = (paths, p);
        Ok(())
    }
}

/// Exactly `0755` and root's (on non-Unix hosts, Unix uid/mode bits don't exist).
fn root_exe(paths: &SystemPaths, m: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::MetadataExt::uid(m) == paths.root_owner().0
            && crate::fsx::mode_of(m) & 0o7777 == 0o755
    }
    #[cfg(not(unix))]
    {
        let _ = (paths, m);
        true
    }
}

/// Keeps [`LIB_DIR`] to the copy the unit runs (`keep`, a name in it): every other entry (an
/// earlier setup's copy under another name, a crashed write's temp file) is removed, and with
/// nothing to keep the directory too. What it removed, as the host names it.
fn prune_lib_dir(paths: &SystemPaths, keep: Option<&std::ffi::OsStr>) -> crate::Result<Vec<PathBuf>> {
    let dir = paths.path(LIB_DIR);
    let host = PathBuf::from(format!("/{LIB_DIR}"));
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => {}
        // Not ours to follow (a symlink's target): the entry itself goes.
        Ok(_) => {
            crate::fsx::remove_any(&dir)?;
            return Ok(vec![host]);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(PropelError::io("stat", &dir, e)),
    }
    let entries = std::fs::read_dir(&dir).map_err(|e| PropelError::io("list", &dir, e))?;
    let mut names = entries
        .map(|e| e.map(|e| e.file_name()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| PropelError::io("list", &dir, e))?;
    names.sort();
    let mut removed = Vec::new();
    for n in names.into_iter().filter(|n| Some(n.as_os_str()) != keep) {
        crate::fsx::remove_any(&dir.join(&n))?;
        removed.push(PathBuf::from(format!(
            "{}/{}",
            host.display(),
            n.to_string_lossy()
        )));
    }
    if keep.is_none() {
        std::fs::remove_dir(&dir).map_err(|e| PropelError::io("remove", &dir, e))?;
        removed.push(host);
    }
    Ok(removed)
}

/// `(group exists, user is a member)` from `/etc/group` text.
pub fn group_membership(etc_group: &str, group: &str, user: Option<&str>) -> (bool, bool) {
    for line in etc_group.lines() {
        let mut f = line.split(':');
        if f.next() != Some(group) {
            continue;
        }
        let members = f.nth(2).unwrap_or("");
        let is_member = user.is_some_and(|u| members.split(',').any(|m| m.trim() == u));
        return (true, is_member);
    }
    (false, false)
}

/// Writes `content` to `path` (atomically, durably) unless it already holds exactly that.
pub fn ensure_file(path: &Path, content: &str, mode: u32) -> crate::Result<Change> {
    Ok(Staged::default().ensure(path, content, mode)?.0)
}

/// Files one step wrote, with what they held before: if the step's activation command fails,
/// they are put back, so the next `setup` sees the change again and retries the command instead
/// of finding the file "unchanged" and never activating it.
#[derive(Debug, Default)]
struct Staged {
    previous: Vec<(PathBuf, Option<String>, u32)>,
}

impl Staged {
    fn ensure(mut self, path: &Path, content: &str, mode: u32) -> crate::Result<(Change, Staged)> {
        let previous = std::fs::read_to_string(path).ok();
        let change = match &previous {
            Some(cur) if cur == content => return Ok((Change::Unchanged, self)),
            Some(_) => Change::Updated,
            None => Change::Created,
        };
        crate::fsx::write_atomic(path, content.as_bytes(), mode)?;
        self.previous.push((path.to_path_buf(), previous, mode));
        Ok((change, self))
    }

    /// Runs `activate` if anything changed, restoring every file if it fails.
    fn activate(self, activate: impl FnOnce() -> crate::Result<()>) -> crate::Result<()> {
        if self.previous.is_empty() {
            return Ok(());
        }
        let Err(e) = activate() else {
            return Ok(());
        };
        for (path, previous, mode) in self.previous.into_iter().rev() {
            // Best effort: the activation error is the one to report.
            let _ = match previous {
                Some(c) => crate::fsx::write_atomic(&path, c.as_bytes(), mode),
                None => std::fs::remove_file(&path).map_err(|e| PropelError::io("remove", &path, e)),
            };
        }
        Err(e)
    }
}

/// udev's rules reloaded and applied to `/dev/kvm` now (not at the next boot), settled before
/// anything opens it: after [`UDEV_RULE`] is installed or removed.
fn reload_udev(run: &dyn Runner) -> crate::Result<()> {
    run.run(&["udevadm", "control", "--reload-rules"])?;
    run.run(&["udevadm", "trigger", "--name-match=kvm"])?;
    run.run(&["udevadm", "settle"])
}

/// Applies the host integration. Idempotent.
pub fn integrate(paths: &SystemPaths, run: &dyn Runner, o: &IntegrateOptions) -> crate::Result<SystemReport> {
    let etc_group = std::fs::read_to_string(paths.path("etc/group")).unwrap_or_default();
    let member = o.member.filter(|u| !u.is_empty() && *u != "root");
    let (exists, is_member) = group_membership(&etc_group, GROUP, member);
    let group = if exists {
        Change::Unchanged
    } else {
        // `-f`: a group only NSS knows (LDAP, sssd) already exists; that's success.
        run.run(&["groupadd", "-f", "--system", GROUP])?;
        Change::Created
    };
    let member_added = match member {
        Some(u) if !is_member => {
            run.run(&["usermod", "-aG", GROUP, u])?;
            Some(u.to_owned())
        }
        _ => None,
    };

    let udev_rule = if o.ci {
        let (c, staged) = Staged::default().ensure(&paths.path(UDEV_RULE_PATH), UDEV_RULE, 0o644)?;
        staged.activate(|| reload_udev(run))?;
        Some(c)
    } else {
        None
    };

    let kvm_msr_reports = quiet_msr_reports(paths)?;

    let (daemon_exe, daemon_copy) = daemon_exe(paths, o.exe)?;
    let (s, staged) = Staged::default().ensure(
        &paths.path(SERVICE_PATH),
        &service_unit(&daemon_exe, o.force_gvisor),
        0o644,
    )?;
    let (k, staged) = staged.ensure(&paths.path(SOCKET_PATH), &socket_unit(), 0o644)?;
    let units = match (s, k) {
        (Change::Unchanged, Change::Unchanged) => Change::Unchanged,
        (Change::Created, Change::Created) => Change::Created,
        _ => Change::Updated,
    };
    staged.activate(|| run.run(&["systemctl", "daemon-reload"]))?;
    // Socket activation (spec §3.2): the first client starts the daemon. Enabled when it isn't
    // (no `sockets.target.wants` link) or isn't listening (no socket file).
    let socket_started = units != Change::Unchanged
        || paths.path(SOCKET_WANTS_PATH).symlink_metadata().is_err()
        || !paths.path(DAEMON_SOCKET.trim_start_matches('/')).exists();
    if socket_started {
        run.run(&["systemctl", "enable", "--now", SOCKET_UNIT])?;
    }
    // A running daemon picks up a changed unit (a moved binary) or a new binary only on a
    // restart, which ends its instances: never while it has work. One running another build is
    // restarted onto this one whenever it is idle, so a restart a busy daemon put off (or a
    // trusted binary upgraded in place) is caught by the next setup, not only the one that wrote.
    let daemon = (o.daemon)();
    let restart = units == Change::Updated
        || daemon_copy == Some(Change::Updated)
        || matches!(&daemon, RunningDaemon::Running { build_id, .. } if build_id != o.build_id);
    let restart_pending = restart
        && matches!(
            daemon,
            RunningDaemon::Running { busy: true, .. } | RunningDaemon::Unknown
        );
    if restart && matches!(daemon, RunningDaemon::Running { busy: false, .. }) {
        run.run(&["systemctl", "try-restart", SERVICE_UNIT])?;
    }
    // The unit names its binary now: an earlier setup's copy under another name (or every copy,
    // when it runs a system binary) is left to no one. A running daemon keeps its open file.
    let keep = daemon_exe
        .parent()
        .filter(|d| *d == Path::new("/").join(LIB_DIR))
        .and(daemon_exe.file_name());
    prune_lib_dir(paths, keep)?;
    Ok(SystemReport {
        group,
        member_added,
        udev_rule,
        kvm_msr_reports,
        units,
        socket_started,
        daemon_exe,
        daemon_copy,
        restart_pending,
    })
}

/// What [`remove`] takes out besides the units and the host files it always removes.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveOptions {
    /// `--purge`: the daemon's own directories, [`STATE_DIR`] and [`RUNTIME_DIR`] ([`purgeable`]).
    pub purge: bool,
}

/// What [`remove`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RemoveReport {
    /// The units stopped and disabled (`propel.socket`, `propel.service`: those installed).
    pub units: Vec<String>,
    /// Every file and directory removed, as the host names it.
    pub removed: Vec<PathBuf>,
    /// The `--purge` directories removed, as the host names them.
    pub purged: Vec<PathBuf>,
}

/// `propel-engine uninstall` on Linux, the reverse of [`integrate`] (the `propel` group stays, as
/// its members may still be in it): the units stopped and disabled, [`LIB_DIR`] removed with every
/// copy of the binary in it (before the units, so a failure leaves them to say there is more to
/// remove), the units removed with their drop-ins and links, the udev rule (udev reloaded and
/// `/dev/kvm` given its default mode back) and the modprobe option; then, with
/// [`RemoveOptions::purge`], the daemon's own directories — checked ([`purgeable`], and that no
/// daemon with other directories runs, whose lock is in these) before anything is stopped, so a
/// refusal leaves everything in place. One that was started by hand in the usual ones shows only
/// once the units are stopped: nothing is removed then. Absent pieces are skipped, so a second
/// run removes nothing.
pub fn remove(paths: &SystemPaths, run: &dyn Runner, o: &RemoveOptions) -> crate::Result<RemoveReport> {
    let purge: Vec<&str> = [STATE_DIR, RUNTIME_DIR]
        .into_iter()
        .filter(|rel| o.purge && paths.path(rel).symlink_metadata().is_ok())
        .collect();
    for rel in &purge {
        purgeable(paths, rel)?;
    }
    // Without the run directory no daemon runs. (A store of it alone: the claim makes no home.)
    let run_dir = paths.path(RUNTIME_DIR);
    let host = purge
        .contains(&RUNTIME_DIR)
        .then(|| crate::store::Store::new(&run_dir, &run_dir));
    let first = |h: &crate::store::Holder| h.in_use(Some("is to be ended first"));
    let elsewhere = |h: &crate::store::Holder| {
        h.daemon
            .as_ref()
            .is_some_and(|d| crate::fsx::real_path(&d.run) != crate::fsx::real_path(&run_dir))
    };
    if let Some(h) = host.as_ref().map(|s| s.holder()).transpose()?.flatten()
        && elsewhere(&h)
    {
        return Err(first(&h));
    }
    let mut r = RemoveReport::default();
    for (unit, rel) in [(SOCKET_UNIT, SOCKET_PATH), (SERVICE_UNIT, SERVICE_PATH)] {
        if paths.path(rel).exists() {
            r.units.push(unit.to_owned());
        }
    }
    if !r.units.is_empty() {
        let mut argv = vec!["systemctl", "disable", "--now"];
        argv.extend(r.units.iter().map(String::as_str));
        run.run(&argv)?;
    }
    // Held until its file is gone with the directory: nothing starts in there meanwhile.
    let _held = match host {
        Some(s) => Some(
            s.claim(crate::store::CLAIM_WAIT)
                .map_err(|e| s.holder().ok().flatten().map_or(e, |h| first(&h)))?,
        ),
        None => None,
    };
    // A daemon that was killed may have left it stopped, and none starts here again.
    #[cfg(target_os = "linux")]
    crate::thp::tidying::goes_on_without(&run_dir, |p| paths.host(p));
    r.removed = prune_lib_dir(paths, None)?;
    let mut gone = |rel: &str| -> crate::Result<bool> {
        let p = paths.path(rel);
        if p.symlink_metadata().is_err() {
            return Ok(false);
        }
        crate::fsx::remove_any(&p)?;
        r.removed.push(Path::new("/").join(rel));
        Ok(true)
    };
    let mut units_gone = false;
    for rel in [
        SERVICE_PATH,
        SOCKET_PATH,
        SERVICE_DROPINS_PATH,
        SOCKET_WANTS_PATH,
        SERVICE_WANTS_PATH,
    ] {
        units_gone |= gone(rel)?;
    }
    let udev_gone = gone(UDEV_RULE_PATH)?;
    gone(KVM_MODPROBE_PATH)?;
    if units_gone {
        run.run(&["systemctl", "daemon-reload"])?;
    }
    if udev_gone {
        // As setup applied it: the node gets its default mode back now, not at the next boot.
        reload_udev(run)?;
    }
    for rel in purge {
        // Again now that the daemon is stopped: what it mounted, it may have unmounted.
        for m in purgeable(paths, rel)? {
            run.run(&["umount", &m.to_string_lossy()])?;
        }
        if rel == RUNTIME_DIR {
            // The hot tier's files held the pages the daemon grew the pool by, so its stop
            // couldn't hand them back; unmounted, they are free, and the record of them goes
            // with the directory.
            crate::hugepool::release(&grown_pool(paths), 0);
        }
        crate::fsx::remove_any(&paths.path(rel))?;
        r.purged.push(Path::new("/").join(rel));
    }
    Ok(r)
}

/// The host's 2 MiB pool with the daemon's record of what it grew ([`crate::hugepool::Pool::host`]
/// for its [`RUNTIME_DIR`]), under the sysroot.
fn grown_pool(paths: &SystemPaths) -> crate::hugepool::Pool {
    crate::hugepool::Pool {
        sysfs: paths.host(Path::new(crate::probe::HUGEPAGES_2M_SYSFS)),
        // The static policy never grows the pool: nothing is recorded to hand back.
        fixed: false,
        meminfo: None,
        vm: None,
        ..crate::hugepool::Pool::host(&paths.path(RUNTIME_DIR))
    }
}

/// What `--purge` unmounts before it removes the daemon's directory `rel` (under the sysroot):
/// the daemon's own mounts strictly inside it, deepest first — source `propel` (the hot tier's
/// hugetlbfs and tmpfs) and the `nsfs` `null-netns` a crashed gVisor sandbox's runsc left. Refused (`env_unsupported`) when the mount table can't be read, or
/// when `rel` is a symlink or a mount point itself, or has anything else mounted inside it (by
/// its path or, under a symlinked ancestor, its resolved one): storage of the operator's, which
/// removing it would descend into.
pub fn purgeable(paths: &SystemPaths, rel: &str) -> crate::Result<Vec<PathBuf>> {
    let dir = paths.path(rel);
    let host = Path::new("/").join(rel);
    let refuse = |why: String| PropelError::EnvUnsupported {
        message: format!(
            "{}: {why}; `--purge` removes only what Propel created",
            host.display()
        ),
        remedy: Some(format!(
            "unmount it, or empty {} yourself, then `sudo propel-engine uninstall --purge` again",
            host.display()
        )),
    };
    if dir.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(refuse("a symlink".into()));
    }
    // The mount table names the resolved path: under a symlinked ancestor (`/var/lib` moved to
    // other storage) a mount inside the directory is listed under where it really is.
    let real = std::fs::canonicalize(&dir).map_err(|e| refuse(format!("can't be resolved: {e}")))?;
    let mi = paths.path("proc/self/mountinfo");
    let mountinfo = std::fs::read_to_string(&mi)
        .map_err(|e| refuse(format!("the mount table ({}) can't be read: {e}", mi.display())))?;
    let mut ours = Vec::new();
    for m in crate::snapshots::hot::mounts(&mountinfo) {
        if m.point == dir || m.point == real {
            return Err(refuse(format!("a mount point ({} {})", m.fstype, m.source)));
        }
        if m.point.starts_with(&dir) || m.point.starts_with(&real) {
            // The hot tier's, or the `null-netns` a crashed gVisor sandbox's runsc left.
            let own = m.source == crate::snapshots::hot::MOUNT_SOURCE
                || (m.fstype == "nsfs"
                    && m.point
                        .file_name()
                        .is_some_and(|n| n == crate::gvisor::NULL_NETNS));
            if !own {
                return Err(refuse(format!(
                    "{} ({} {}) is mounted inside it",
                    m.point.display(),
                    m.fstype,
                    m.source
                )));
            }
            ours.push(m.point);
        }
    }
    ours.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    Ok(ours)
}

/// Turns KVM's ignored-MSR reports off on any host whose KVM has the parameter: it only silences
/// log lines. The live parameter covers this boot; the modprobe.d option every later load of the
/// module (a reboot, `modprobe -r kvm`). A kernel without the parameter (arm64 KVM has none)
/// gets neither.
fn quiet_msr_reports(paths: &SystemPaths) -> crate::Result<Option<MsrReports>> {
    let Some(runtime) = quiet_msr_parameter(&paths.path(KVM_REPORT_IGNORED_MSRS))? else {
        return Ok(None);
    };
    let persisted = ensure_file(&paths.path(KVM_MODPROBE_PATH), KVM_MODPROBE_CONF, 0o644)?;
    Ok(Some(MsrReports { runtime, persisted }))
}

/// The live parameter; `None` when it doesn't exist. A sysfs parameter is written in place, never
/// renamed over.
fn quiet_msr_parameter(param: &Path) -> crate::Result<Option<Change>> {
    let Ok(cur) = std::fs::read_to_string(param) else {
        return Ok(None);
    };
    if crate::probe::kernel_bool(&cur) == Some(false) {
        return Ok(Some(Change::Unchanged));
    }
    std::fs::write(param, "N\n").map_err(|e| PropelError::io("write", param, e))?;
    Ok(Some(Change::Updated))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    type Rec = RecordingRunner;

    #[cfg(unix)]
    /// What `systemctl enable --now propel.socket` leaves behind.
    fn activated(paths: &SystemPaths) {
        let wants = paths.path(SOCKET_WANTS_PATH);
        std::fs::create_dir_all(wants.parent().unwrap()).unwrap();
        let _ = std::os::unix::fs::symlink("../propel.socket", &wants);
        let sock = paths.path(DAEMON_SOCKET.trim_start_matches('/'));
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        std::fs::write(sock, "").unwrap();
    }

    /// The build of every test's `exe`.
    const BUILD: &str = "b1";

    /// A daemon running [`BUILD`] with no work.
    fn idle() -> RunningDaemon {
        RunningDaemon::Running {
            build_id: BUILD.into(),
            busy: false,
        }
    }

    /// A daemon running [`BUILD`] with an instance.
    fn busy() -> RunningDaemon {
        RunningDaemon::Running {
            build_id: BUILD.into(),
            busy: true,
        }
    }

    fn opts(ci: bool, member: Option<&str>) -> IntegrateOptions<'_> {
        IntegrateOptions {
            ci,
            exe: Path::new("/usr/local/bin/propel-engine"),
            member,
            force_gvisor: false,
            build_id: BUILD,
            daemon: &idle,
        }
    }

    /// A sysroot at `dir` with `propel-engine` installed as a system binary in `/usr/local/bin` and
    /// `/usr/bin`: `0755` files in `0755` directories, owned by the sysroot's owner (the test's
    /// root, [`SystemPaths::root_owner`]).
    fn sysroot(dir: &Path) -> SystemPaths {
        use std::os::unix::fs::PermissionsExt;
        let paths = SystemPaths {
            sysroot: dir.to_path_buf(),
        };
        for d in ["usr/local/bin", "usr/bin"] {
            let d = paths.path(d);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(d.join("propel-engine"), "system propel").unwrap();
            std::fs::set_permissions(d.join("propel-engine"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        paths
    }

    #[test]
    fn group_membership_parses_etc_group() {
        let g = "root:x:0:\nkvm:x:993:alice\npropel:x:990:alice,bob\n";
        assert_eq!(group_membership(g, "propel", Some("bob")), (true, true));
        assert_eq!(group_membership(g, "propel", Some("carol")), (true, false));
        assert_eq!(group_membership(g, "propel", None), (true, false));
        assert_eq!(group_membership(g, "docker", Some("bob")), (false, false));
        assert_eq!(
            group_membership("propel:x:990", "propel", Some("a")),
            (true, false)
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_run_installs_everything_and_second_run_changes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let paths = sysroot(d.path());
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "root:x:0:\n").unwrap();
        let r = Rec::default();
        let rep = integrate(&paths, &r, &opts(true, Some("runner"))).unwrap();
        assert_eq!(
            rep,
            SystemReport {
                group: Change::Created,
                member_added: Some("runner".into()),
                udev_rule: Some(Change::Created),
                kvm_msr_reports: None,
                units: Change::Created,
                socket_started: true,
                daemon_exe: PathBuf::from("/usr/local/bin/propel-engine"),
                daemon_copy: None,
                restart_pending: false,
            }
        );
        assert!(rep.changed());
        assert_eq!(
            r.lines(),
            [
                "groupadd -f --system propel",
                "usermod -aG propel runner",
                "udevadm control --reload-rules",
                "udevadm trigger --name-match=kvm",
                "udevadm settle",
                "systemctl daemon-reload",
                "systemctl enable --now propel.socket"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(paths.path(UDEV_RULE_PATH)).unwrap(),
            UDEV_RULE
        );
        assert!(
            !paths.path(KVM_MODPROBE_PATH).exists(),
            "no KVM MSR parameter, no option"
        );
        let svc = std::fs::read_to_string(paths.path(SERVICE_PATH)).unwrap();
        assert!(svc.contains("ExecStart=/usr/local/bin/propel-engine serve\n"));
        let forced = service_unit(Path::new("/usr/local/bin/propel-engine"), true);
        assert!(forced.contains("ExecStart=/usr/local/bin/propel-engine serve --backend gvisor\n"));
        assert!(
            svc.contains("Delegate=yes")
                && svc.contains("KillMode=mixed")
                && svc.contains("TimeoutStopSec=100")
                && svc.contains("NotifyAccess=main\n")
                && svc.contains(" run-propel-shm.mount run-propel-hugetlbfs.mount run-propel-dump.mount\n")
                && svc.contains("LimitNOFILE=65536\n")
        );
        assert_eq!(
            std::fs::read_to_string(paths.path(SOCKET_PATH)).unwrap(),
            socket_unit()
        );
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(paths.path(SOCKET_PATH))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o777, 0o644);

        // The group now exists with the member (what groupadd/usermod would have done), and the
        // socket listens.
        std::fs::write(paths.path("etc/group"), "root:x:0:\npropel:x:990:runner\n").unwrap();
        activated(&paths);
        let r2 = Rec::default();
        let rep2 = integrate(&paths, &r2, &opts(true, Some("runner"))).unwrap();
        assert!(!rep2.changed(), "{rep2:?}");
        assert!(r2.lines().is_empty(), "{:?}", r2.lines());

        // A socket that stopped listening (the unit was disabled or stopped) is started again.
        std::fs::remove_file(paths.path(DAEMON_SOCKET.trim_start_matches('/'))).unwrap();
        let r3 = Rec::default();
        let rep3 = integrate(&paths, &r3, &opts(true, Some("runner"))).unwrap();
        assert!(rep3.socket_started && rep3.changed());
        assert_eq!(r3.lines(), ["systemctl enable --now propel.socket"]);
    }

    /// A sysroot whose `propel` group exists and whose KVM reports ignored MSRs (`raw`).
    fn msr_host(raw: Option<&str>) -> (tempfile::TempDir, SystemPaths) {
        let d = tempfile::tempdir().unwrap();
        let paths = sysroot(d.path());
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "propel:x:990:\n").unwrap();
        activated(&paths);
        if let Some(raw) = raw {
            let param = paths.path(KVM_REPORT_IGNORED_MSRS);
            std::fs::create_dir_all(param.parent().unwrap()).unwrap();
            std::fs::write(&param, raw).unwrap();
        }
        (d, paths)
    }

    #[cfg(unix)]
    #[test]
    fn every_setup_turns_ignored_msr_reports_off_and_persists_it() {
        for ci in [false, true] {
            let (_d, paths) = msr_host(Some("Y\n"));
            let param = paths.path(KVM_REPORT_IGNORED_MSRS);
            let conf = paths.path(KVM_MODPROBE_PATH);

            let r = Rec::default();
            let rep = integrate(&paths, &r, &opts(ci, None)).unwrap();
            assert_eq!(
                rep.kvm_msr_reports,
                Some(MsrReports {
                    runtime: Change::Updated,
                    persisted: Change::Created,
                }),
                "ci={ci}"
            );
            assert!(rep.changed());
            assert_eq!(std::fs::read_to_string(&param).unwrap(), "N\n");
            assert_eq!(std::fs::read_to_string(&conf).unwrap(), KVM_MODPROBE_CONF);
            assert!(KVM_MODPROBE_CONF.ends_with("\noptions kvm report_ignored_msrs=0\n"));
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(&conf).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o644);
            assert!(
                !r.lines().iter().any(|l| l.contains("modprobe")),
                "takes effect at the next load: {:?}",
                r.lines()
            );

            let r = Rec::default();
            let rep = integrate(&paths, &r, &opts(ci, None)).unwrap();
            assert_eq!(
                rep.kvm_msr_reports,
                Some(MsrReports {
                    runtime: Change::Unchanged,
                    persisted: Change::Unchanged,
                })
            );
            assert!(!rep.changed(), "{rep:?}");
            assert!(r.lines().is_empty(), "{:?}", r.lines());
        }
    }

    /// Each half is checked on its own: a reboot turns the reports back on with the option still
    /// in place, and a hand-edited option is put back while the module stays quiet.
    #[test]
    fn msr_reports_repair_whichever_half_drifted() {
        let (_d, paths) = msr_host(Some("0"));
        let conf = paths.path(KVM_MODPROBE_PATH);
        let rep = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert_eq!(
            rep.kvm_msr_reports,
            Some(MsrReports {
                runtime: Change::Unchanged,
                persisted: Change::Created,
            }),
            "`0` already reads as off"
        );

        std::fs::write(&conf, "options kvm report_ignored_msrs=1\n").unwrap();
        let rep = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert_eq!(
            rep.kvm_msr_reports,
            Some(MsrReports {
                runtime: Change::Unchanged,
                persisted: Change::Updated,
            })
        );
        assert!(rep.changed());
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), KVM_MODPROBE_CONF);

        std::fs::write(paths.path(KVM_REPORT_IGNORED_MSRS), "Y\n").unwrap();
        let rep = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert_eq!(
            rep.kvm_msr_reports,
            Some(MsrReports {
                runtime: Change::Updated,
                persisted: Change::Unchanged,
            })
        );
        assert!(rep.changed());
    }

    /// No parameter (kvm not loaded, or arm64 KVM): nothing is written, not even the option.
    #[test]
    fn without_the_msr_parameter_nothing_is_written() {
        let (_d, paths) = msr_host(None);
        let rep = integrate(&paths, &Rec::default(), &opts(true, None)).unwrap();
        assert_eq!(rep.kvm_msr_reports, None);
        assert!(!paths.path(KVM_MODPROBE_PATH).exists());
        assert!(!paths.path(KVM_REPORT_IGNORED_MSRS).exists());
    }

    #[test]
    fn an_unwritable_msr_option_is_an_io_error() {
        let (_d, paths) = msr_host(Some("Y\n"));
        // `etc/modprobe.d` is a file, so the option's directory can't be created.
        std::fs::write(paths.path("etc/modprobe.d"), "").unwrap();
        let e = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap_err();
        assert!(e.to_string().contains("modprobe.d"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_msr_parameter_is_an_io_error() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let param = d.path().join("report_ignored_msrs");
        std::fs::write(&param, "Y\n").unwrap();
        std::fs::set_permissions(&param, std::fs::Permissions::from_mode(0o444)).unwrap();
        match quiet_msr_parameter(&param) {
            Err(e) => assert!(e.to_string().contains("report_ignored_msrs"), "{e}"),
            // Root ignores the mode bits; the write then succeeds.
            Ok(c) => assert_eq!(c, Some(Change::Updated)),
        }
    }

    #[test]
    fn without_ci_there_is_no_udev_rule_and_root_is_never_added() {
        let d = tempfile::tempdir().unwrap();
        let paths = sysroot(d.path());
        let r = Rec::default();
        let rep = integrate(&paths, &r, &opts(false, Some("root"))).unwrap();
        assert_eq!(rep.udev_rule, None);
        assert_eq!(rep.member_added, None);
        assert!(!paths.path(UDEV_RULE_PATH).exists());
        assert_eq!(
            r.lines(),
            [
                "groupadd -f --system propel",
                "systemctl daemon-reload",
                "systemctl enable --now propel.socket"
            ]
        );
    }

    #[test]
    fn a_changed_unit_is_updated_and_reloaded() {
        let d = tempfile::tempdir().unwrap();
        let paths = sysroot(d.path());
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "propel:x:990:\n").unwrap();
        integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        let mut o = opts(false, None);
        o.exe = Path::new("/usr/bin/propel-engine");
        let r = Rec::default();
        let rep = integrate(&paths, &r, &o).unwrap();
        assert_eq!(rep.units, Change::Updated);
        assert_eq!(
            r.lines(),
            [
                "systemctl daemon-reload",
                "systemctl enable --now propel.socket",
                "systemctl try-restart propel.service"
            ]
        );
        assert_eq!(
            ensure_file(&paths.path(SOCKET_PATH), &socket_unit(), 0o644).unwrap(),
            Change::Unchanged
        );
    }

    /// A failed activation puts the files back, so the next run sees the change and retries it.
    #[test]
    fn a_failed_reload_rolls_its_files_back() {
        let d = tempfile::tempdir().unwrap();
        let paths = sysroot(d.path());
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "propel:x:990:\n").unwrap();
        let e = integrate(&paths, &Rec::failing(&["udevadm"]), &opts(true, None)).unwrap_err();
        assert!(
            e.to_string().contains("udevadm ") && e.to_string().ends_with(" failed"),
            "{e}"
        );
        assert!(!paths.path(UDEV_RULE_PATH).exists(), "a created rule is removed");

        // Units: an update is reverted to the old content, a creation removed.
        integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        let old = std::fs::read_to_string(paths.path(SERVICE_PATH)).unwrap();
        let mut o = opts(false, None);
        o.exe = Path::new("/usr/bin/propel-engine");
        let e = integrate(&paths, &Rec::failing(&["systemctl"]), &o).unwrap_err();
        assert!(
            e.to_string().contains("systemctl ") && e.to_string().ends_with(" failed"),
            "{e}"
        );
        assert_eq!(std::fs::read_to_string(paths.path(SERVICE_PATH)).unwrap(), old);
        assert_eq!(
            std::fs::read_to_string(paths.path(SOCKET_PATH)).unwrap(),
            socket_unit(),
            "an unchanged file is left alone"
        );
        let r = Rec::default();
        assert_eq!(integrate(&paths, &r, &o).unwrap().units, Change::Updated);
        assert_eq!(
            r.lines(),
            [
                "systemctl daemon-reload",
                "systemctl enable --now propel.socket",
                "systemctl try-restart propel.service"
            ],
            "retried"
        );
    }

    #[test]
    fn the_socket_unit_serves_the_group() {
        let u = socket_unit();
        assert!(u.contains(&format!("ListenStream={DAEMON_SOCKET}\n")));
        assert!(u.contains(&format!("SocketGroup={GROUP}\n")));
        assert!(RealRunner.run(&[]).is_err());
    }

    #[test]
    fn command_failures_propagate() {
        let d = tempfile::tempdir().unwrap();
        let paths = sysroot(d.path());
        let r = Rec::failing(&["groupadd"]);
        let e = integrate(&paths, &r, &opts(false, None)).unwrap_err();
        assert!(e.to_string().contains("groupadd ") && e.to_string().ends_with(" failed"));
    }

    #[test]
    fn only_root_only_binaries_directly_in_system_dirs_are_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let paths = sysroot(d.path());
        let lib = paths.path(LIB_DIR);
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::set_permissions(&lib, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(lib.join("propel-engine"), "x").unwrap();
        std::fs::set_permissions(lib.join("propel-engine"), std::fs::Permissions::from_mode(0o755)).unwrap();
        for ok in [
            "/usr/local/bin/propel-engine",
            "/usr/bin/propel-engine",
            "/usr/local/lib/propel/propel-engine",
        ] {
            assert!(trusted_exe(&paths, Path::new(ok)), "{ok}");
        }
        std::fs::create_dir_all(paths.path("usr/local/bin/sub")).unwrap();
        std::fs::write(paths.path("usr/local/bin/sub/propel"), "x").unwrap();
        std::os::unix::fs::symlink("propel-engine", paths.path("usr/local/bin/link")).unwrap();
        std::fs::create_dir_all(paths.path("usr/bin/dir")).unwrap();
        for no in [
            "/home/u/.propel/engine/0.2.0/propel-engine",
            "/usr/local/bin/sub/propel",
            "/usr/local/bin/../../home/u/propel",
            "/usr/local/bin/./propel",
            "usr/local/bin/propel-engine",
            "/usr/local/bin/missing",
            "/usr/local/bin/link",
            "/usr/bin/dir",
            "/tmp/propel",
            "/",
        ] {
            assert!(!trusted_exe(&paths, Path::new(no)), "{no}");
        }
        // Writable by others than root: the binary, or the directory it is in.
        let exe = Path::new("/usr/local/bin/propel-engine");
        let file = paths.host(exe);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(!trusted_exe(&paths, exe), "group-writable binary");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dir = paths.path("usr/local/bin");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!trusted_exe(&paths, exe), "world-writable directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(trusted_exe(&paths, exe));
    }

    #[test]
    fn root_only_means_roots_and_writable_by_root_alone() {
        assert!(root_only_bits(0, 0o100755, 0));
        assert!(root_only_bits(0, 0o040555, 0));
        assert!(root_only_bits(1000, 0o755, 1000), "a test sysroot's owner");
        assert!(!root_only_bits(1000, 0o755, 0), "a user's");
        assert!(!root_only_bits(0, 0o775, 0), "group-writable");
        assert!(!root_only_bits(0, 0o757, 0), "world-writable");
        // The real host's root is uid 0.
        assert_eq!(SystemPaths::default().root_owner(), (0, 0));
    }

    #[test]
    fn options_debug_without_the_daemon_probe() {
        let o = opts(true, Some("u"));
        assert_eq!((o.daemon)(), idle());
        assert_eq!(
            format!("{o:?}"),
            "IntegrateOptions { ci: true, exe: \"/usr/local/bin/propel-engine\", member: Some(\"u\"), \
             force_gvisor: false, build_id: \"b1\", .. }"
        );
    }

    #[test]
    fn unit_paths_are_plain_unix_paths() {
        for ok in ["/usr/local/bin/propel-engine", "/a"] {
            assert!(plain_unix_path(Path::new(ok)), "{ok}");
        }
        for no in [
            "usr/bin/propel-engine",
            "/usr/./bin",
            "/usr/../bin",
            "/usr//bin",
            "/usr/bin/",
            "/usr\\bin",
            "/",
            "",
            "propel",
        ] {
            assert!(!plain_unix_path(Path::new(no)), "{no}");
        }
        let paths = SystemPaths {
            sysroot: PathBuf::from("/sys"),
        };
        assert_eq!(
            paths.host(Path::new("/usr/bin/propel-engine")),
            Path::new("/sys/usr/bin/propel-engine")
        );
        assert_eq!(paths.host(Path::new("rel")), Path::new("/sys/rel"));
    }

    #[test]
    fn the_units_name_the_daemons_own_directories() {
        let u = service_unit(Path::new("/usr/local/bin/propel-engine"), false);
        assert!(
            u.contains("\nStateDirectory=propel\n") && u.contains("\nRuntimeDirectory=propel\n"),
            "{u}"
        );
        assert_eq!(
            Path::new("/var/lib").join("propel"),
            Path::new("/").join(STATE_DIR)
        );
        assert_eq!(Path::new("/run").join("propel"), Path::new("/").join(RUNTIME_DIR));
        // The daemon's default run dir is the one a purge removes.
        assert_eq!(format!("/{RUNTIME_DIR}"), crate::store::RUN_DIR);
        assert_eq!(
            Path::new(DAEMON_SOCKET).parent(),
            Some(Path::new("/").join(RUNTIME_DIR).as_path())
        );
    }

    /// A sysroot (`sys` in the temp dir) with the `propel` group and a listening socket, and a
    /// binary in a user's home (`/home/u/.propel/engine/propel-engine` under it) holding `bytes`.
    fn home_binary(bytes: &[u8]) -> (tempfile::TempDir, SystemPaths, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let paths = sysroot(&d.path().join("sys"));
        std::fs::create_dir_all(paths.path("etc")).unwrap();
        std::fs::write(paths.path("etc/group"), "propel:x:990:\n").unwrap();
        activated(&paths);
        let exe = PathBuf::from("/home/u/.propel/engine/propel-engine");
        user_binary(&paths, &exe, bytes);
        (d, paths, exe)
    }

    /// `bytes` at host path `exe` under the sysroot.
    fn user_binary(paths: &SystemPaths, exe: &Path, bytes: &[u8]) {
        let p = paths.host(exe);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bytes).unwrap();
    }

    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_binary_outside_system_dirs_runs_from_a_root_owned_copy() {
        use std::os::unix::fs::PermissionsExt;
        let (d, paths, exe) = home_binary(b"build 1");
        let mut o = opts(false, None);
        o.exe = &exe;
        let copy = paths.path(LIB_DIR).join("propel-engine");
        let r = Rec::default();
        let rep = integrate(&paths, &r, &o).unwrap();
        assert_eq!(
            (rep.daemon_exe.as_path(), rep.daemon_copy),
            (
                Path::new("/usr/local/lib/propel/propel-engine"),
                Some(Change::Created)
            )
        );
        let svc = std::fs::read_to_string(paths.path(SERVICE_PATH)).unwrap();
        assert!(
            svc.contains("ExecStart=/usr/local/lib/propel/propel-engine serve\n"),
            "{svc}"
        );
        assert!(
            !svc.contains("/home/") && !svc.contains(&*d.path().to_string_lossy()),
            "root never runs a user's binary: {svc}"
        );
        assert_eq!(std::fs::read(&copy).unwrap(), b"build 1");
        assert_eq!(mode(&copy), 0o755);
        assert_eq!(mode(&paths.path(LIB_DIR)), 0o755);
        assert!(trusted_exe(&paths, &rep.daemon_exe), "the copy is root's alone");
        assert_eq!(
            r.lines(),
            ["systemctl daemon-reload", "systemctl enable --now propel.socket"]
        );

        // The same binary again: nothing to do.
        let r = Rec::default();
        let rep = integrate(&paths, &r, &o).unwrap();
        assert_eq!(rep.daemon_copy, Some(Change::Unchanged));
        assert!(!rep.changed() && r.lines().is_empty(), "{:?}", r.lines());

        // A new build is copied again and the idle daemon restarted onto it; the unit stays.
        std::fs::write(paths.host(&exe), b"build 2").unwrap();
        let r = Rec::default();
        let rep = integrate(&paths, &r, &o).unwrap();
        assert_eq!(
            (rep.daemon_copy, rep.units, rep.restart_pending),
            (Some(Change::Updated), Change::Unchanged, false)
        );
        assert!(rep.changed());
        assert_eq!(r.lines(), ["systemctl try-restart propel.service"]);
        assert_eq!(std::fs::read(&copy).unwrap(), b"build 2");

        // A busy daemon is never restarted under its instances: the restart waits.
        std::fs::write(paths.host(&exe), b"build 3").unwrap();
        let r = Rec::default();
        let rep = integrate(&paths, &r, &IntegrateOptions { daemon: &busy, ..o }).unwrap();
        assert!(rep.restart_pending && rep.daemon_copy == Some(Change::Updated));
        assert!(r.lines().is_empty(), "{:?}", r.lines());
        assert_eq!(std::fs::read(&copy).unwrap(), b"build 3");

        // Nothing changes on the next run, but the daemon still runs the build before: the
        // restart stays pending while it is busy, and happens once it is idle.
        let old_build = |busy| {
            move || RunningDaemon::Running {
                build_id: "b0".into(),
                busy,
            }
        };
        let (busy_old, idle_old) = (old_build(true), old_build(false));
        let r = Rec::default();
        let rep = integrate(
            &paths,
            &r,
            &IntegrateOptions {
                daemon: &busy_old,
                ..o
            },
        )
        .unwrap();
        assert_eq!(
            (rep.daemon_copy, rep.units, rep.restart_pending),
            (Some(Change::Unchanged), Change::Unchanged, true)
        );
        assert!(r.lines().is_empty(), "{:?}", r.lines());
        let r = Rec::default();
        let rep = integrate(
            &paths,
            &r,
            &IntegrateOptions {
                daemon: &idle_old,
                ..o
            },
        )
        .unwrap();
        assert!(!rep.restart_pending);
        assert_eq!(r.lines(), ["systemctl try-restart propel.service"]);
        // A daemon that can't be asked is as good as busy; a stopped one needs no restart.
        let unknown = || RunningDaemon::Unknown;
        let stopped = || RunningDaemon::Stopped;
        std::fs::write(paths.host(&exe), b"build 4").unwrap();
        let rep = integrate(
            &paths,
            &Rec::default(),
            &IntegrateOptions {
                daemon: &unknown,
                ..o
            },
        )
        .unwrap();
        assert!(rep.restart_pending);
        std::fs::write(paths.host(&exe), b"build 5").unwrap();
        let r = Rec::default();
        let rep = integrate(
            &paths,
            &r,
            &IntegrateOptions {
                daemon: &stopped,
                ..o
            },
        )
        .unwrap();
        assert!(!rep.restart_pending && r.lines().is_empty(), "{:?}", r.lines());

        // A copy or a directory whose mode drifted is repaired.
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::set_permissions(paths.path(LIB_DIR), std::fs::Permissions::from_mode(0o777)).unwrap();
        let rep = integrate(&paths, &Rec::default(), &o).unwrap();
        assert_eq!(rep.daemon_copy, Some(Change::Updated));
        assert_eq!((mode(&copy), mode(&paths.path(LIB_DIR))), (0o755, 0o755));

        // Set up again from a system directory: the unit runs that, and the copy goes with its
        // directory.
        let rep = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert_eq!(
            (rep.daemon_exe.as_path(), rep.daemon_copy, rep.units),
            (Path::new("/usr/local/bin/propel-engine"), None, Change::Updated)
        );
        assert!(!paths.path(LIB_DIR).exists());
        // Nothing to remove the second time.
        integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
    }

    /// `/usr/local/lib/propel` is Propel's: it holds the one copy the unit runs, and uninstall
    /// leaves nothing of it behind. A pre-rename host's copy (`propel`) goes on the next setup.
    #[test]
    fn setup_under_another_name_then_uninstall_leaves_no_orphans() {
        let (_d, paths, _) = home_binary(b"engine");
        let exe = PathBuf::from("/home/u/.propel/bin/propel");
        user_binary(&paths, &exe, b"propel");
        let mut o = opts(false, None);
        o.exe = &exe;
        let rep = integrate(&paths, &Rec::default(), &o).unwrap();
        assert_eq!(rep.daemon_exe, Path::new("/usr/local/lib/propel/propel"));
        // A crashed write's temp file.
        std::fs::write(paths.path(LIB_DIR).join(".propel.tmp-1"), "").unwrap();
        let engine = PathBuf::from("/home/u/.propel/engine/propel-engine");
        o.exe = &engine;
        let rep = integrate(&paths, &Rec::default(), &o).unwrap();
        assert_eq!(rep.daemon_exe, Path::new("/usr/local/lib/propel/propel-engine"));
        let names: Vec<_> = std::fs::read_dir(paths.path(LIB_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["propel-engine"]);
        let rep = remove(&paths, &Rec::default(), &RemoveOptions::default()).unwrap();
        assert_eq!(
            rep.removed[..2],
            [
                PathBuf::from("/usr/local/lib/propel/propel-engine"),
                PathBuf::from("/usr/local/lib/propel")
            ]
        );
        assert!(!paths.path(LIB_DIR).exists());
    }

    /// A binary in a system directory that someone else than root could change is copied.
    #[test]
    fn a_system_binary_writable_by_others_runs_from_a_copy() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, paths, _) = home_binary(b"x");
        let dir = paths.path("usr/local/bin");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        let rep = integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert_eq!(
            (rep.daemon_exe.as_path(), rep.daemon_copy),
            (
                Path::new("/usr/local/lib/propel/propel-engine"),
                Some(Change::Created)
            )
        );
        assert_eq!(
            std::fs::read(paths.path(LIB_DIR).join("propel-engine")).unwrap(),
            b"system propel"
        );
    }

    #[test]
    fn a_binary_that_cant_be_copied_fails_setup() {
        let (_d, paths, exe) = home_binary(b"x");
        let mut o = opts(false, None);
        o.exe = Path::new("propel-engine");
        let e = integrate(&paths, &Rec::default(), &o).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument, "{e}");
        let missing = exe.with_file_name("missing");
        o.exe = &missing;
        let e = integrate(&paths, &Rec::default(), &o).unwrap_err();
        assert!(e.to_string().contains("missing"), "{e}");
        assert!(!paths.path(SERVICE_PATH).exists(), "no unit names it");
        // `usr/local/lib/propel` is a file, or a symlink: refused, never written through.
        o.exe = &exe;
        std::fs::create_dir_all(paths.path("usr/local/lib")).unwrap();
        std::fs::write(paths.path(LIB_DIR), "").unwrap();
        let e = integrate(&paths, &Rec::default(), &o).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported, "{e}");
        std::fs::remove_file(paths.path(LIB_DIR)).unwrap();
        let elsewhere = paths.path("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, paths.path(LIB_DIR)).unwrap();
        let e = integrate(&paths, &Rec::default(), &o).unwrap_err();
        assert!(e.to_string().contains("not a directory"), "{e}");
        assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none());
        // Run from a system binary, a symlink there is removed, never followed.
        std::fs::write(elsewhere.join("keep"), "").unwrap();
        integrate(&paths, &Rec::default(), &opts(false, None)).unwrap();
        assert!(paths.path(LIB_DIR).symlink_metadata().is_err());
        assert!(elsewhere.join("keep").exists());
    }

    /// Everything a CI setup from a user's binary installs, plus the WSL2 bridge's drop-in and boot link.
    fn installed() -> (tempfile::TempDir, SystemPaths) {
        let (d, paths, exe) = home_binary(b"propel");
        let param = paths.path(KVM_REPORT_IGNORED_MSRS);
        std::fs::create_dir_all(param.parent().unwrap()).unwrap();
        std::fs::write(&param, "Y\n").unwrap();
        let mut o = opts(true, None);
        o.exe = &exe;
        integrate(&paths, &Rec::default(), &o).unwrap();
        let dropin = paths.path(SERVICE_DROPINS_PATH).join("wsl-idle.conf");
        std::fs::create_dir_all(dropin.parent().unwrap()).unwrap();
        std::fs::write(&dropin, "[Service]\n").unwrap();
        let wants = paths.path(SERVICE_WANTS_PATH);
        std::fs::create_dir_all(wants.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("../propel.service", &wants).unwrap();
        (d, paths)
    }

    #[test]
    fn remove_takes_out_everything_setup_installed_and_keeps_data() {
        let (_d, paths) = installed();
        let data = paths.path(STATE_DIR);
        std::fs::create_dir_all(&data).unwrap();
        // Whatever else is in /usr/local/lib/propel is Propel's too.
        std::fs::write(paths.path(LIB_DIR).join("other"), "").unwrap();
        let r = Rec::default();
        let rep = remove(&paths, &r, &RemoveOptions::default()).unwrap();
        assert_eq!(rep.units, ["propel.socket", "propel.service"]);
        assert_eq!(
            rep.removed,
            [
                "/usr/local/lib/propel/other",
                "/usr/local/lib/propel/propel-engine",
                "/usr/local/lib/propel",
                "/etc/systemd/system/propel.service",
                "/etc/systemd/system/propel.socket",
                "/etc/systemd/system/propel.service.d",
                "/etc/systemd/system/sockets.target.wants/propel.socket",
                "/etc/systemd/system/multi-user.target.wants/propel.service",
                "/etc/udev/rules.d/99-propel-kvm.rules",
                "/etc/modprobe.d/propel-kvm.conf",
            ]
            .map(PathBuf::from)
        );
        assert!(rep.purged.is_empty());
        assert_eq!(
            r.lines(),
            [
                "systemctl disable --now propel.socket propel.service",
                "systemctl daemon-reload",
                "udevadm control --reload-rules",
                "udevadm trigger --name-match=kvm",
                "udevadm settle"
            ]
        );
        for rel in [
            SERVICE_PATH,
            SOCKET_PATH,
            SERVICE_DROPINS_PATH,
            UDEV_RULE_PATH,
            LIB_DIR,
        ] {
            assert!(paths.path(rel).symlink_metadata().is_err(), "{rel}");
        }
        assert!(data.exists(), "no --purge: the data stays");
        assert!(paths.path("etc/group").exists(), "the group stays");

        // Nothing is left: a second run removes and runs nothing.
        let r = Rec::default();
        assert_eq!(
            remove(&paths, &r, &RemoveOptions::default()).unwrap(),
            RemoveReport::default()
        );
        assert!(r.lines().is_empty());
    }

    /// A daemon was killed while a guest started, and none has set it back.
    #[cfg(target_os = "linux")]
    #[test]
    fn remove_sets_back_what_a_killed_daemon_left_the_kernel_at() {
        for o in [RemoveOptions::default(), purge()] {
            let (_d, paths) = installed();
            mountinfo(&paths, "22 1 0:5 / /run rw - tmpfs tmpfs rw\n");
            for (f, v) in [
                ("proc/sys/vm/compaction_proactiveness", "0\n"),
                ("proc/sys/kernel/random/boot_id", "b1\n"),
                ("run/propel/compaction_proactiveness.was", "b1 35"),
            ] {
                std::fs::create_dir_all(paths.path(f).parent().unwrap()).unwrap();
                std::fs::write(paths.path(f), v).unwrap();
            }
            remove(&paths, &Rec::default(), &o).unwrap();
            let now = std::fs::read_to_string(paths.path("proc/sys/vm/compaction_proactiveness")).unwrap();
            assert_eq!(now, "35", "{o:?}");
        }
    }

    #[test]
    fn a_failed_lib_dir_removal_keeps_the_units() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, paths) = installed();
        // A directory in it that can't be emptied (not as root, which ignores the mode).
        let stuck = paths.path(LIB_DIR).join("stuck");
        std::fs::create_dir_all(&stuck).unwrap();
        std::fs::write(stuck.join("f"), "").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o555)).unwrap();
        let res = remove(&paths, &Rec::default(), &RemoveOptions::default());
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o755)).unwrap();
        if crate::is_root() {
            return;
        }
        assert!(res.is_err());
        assert!(paths.path(SERVICE_PATH).exists(), "a second run finds them");
    }

    /// `/proc/self/mountinfo` under the sysroot.
    fn mountinfo(paths: &SystemPaths, text: &str) {
        let mi = paths.path("proc/self/mountinfo");
        std::fs::create_dir_all(mi.parent().unwrap()).unwrap();
        std::fs::write(&mi, text).unwrap();
    }

    fn purge() -> RemoveOptions {
        RemoveOptions { purge: true }
    }

    #[test]
    fn purge_unmounts_the_daemons_own_mounts_then_removes_its_directories() {
        let (_d, paths) = installed();
        let (data, run) = (paths.path(STATE_DIR), paths.path(RUNTIME_DIR));
        std::fs::create_dir_all(data.join("snapshots")).unwrap();
        std::fs::create_dir_all(run.join("hugetlbfs")).unwrap();
        // The pool the daemon grew by 3 pages, which the hot tier's files held at its stop.
        let sysfs = paths.host(Path::new(crate::probe::HUGEPAGES_2M_SYSFS));
        std::fs::create_dir_all(&sysfs).unwrap();
        for (f, v) in [
            ("nr_hugepages", 10),
            ("free_hugepages", 6),
            ("resv_hugepages", 0),
            ("surplus_hugepages", 0),
        ] {
            std::fs::write(sysfs.join(f), format!("{v}\n")).unwrap();
        }
        std::fs::write(run.join("hugepages.grown"), "3").unwrap();
        mountinfo(
            &paths,
            &format!(
                "22 1 0:5 / /run rw - tmpfs tmpfs rw\n\
                 40 22 0:40 / {run}/shm rw - tmpfs propel rw\n\
                 42 22 0:42 / {run}/hugetlbfs rw - hugetlbfs propel rw\n\
                 41 40 0:41 / {run}/shm/x rw - tmpfs propel rw\n\
                 44 22 0:4 net:[4026532000] {run}/instances/i1/runsc/null-netns rw - nsfs nsfs rw\n\
                 43 22 0:43 / {run}2/other rw - tmpfs tmpfs rw\n",
                run = run.display()
            ),
        );
        let r = Rec::default();
        let rep = remove(&paths, &r, &purge()).unwrap();
        assert_eq!(
            rep.purged,
            [Path::new("/var/lib/propel"), Path::new("/run/propel")]
        );
        assert!(!data.exists() && !run.exists());
        let lines = r.lines();
        assert_eq!(
            lines[lines.len() - 4..],
            [
                format!("umount {}/instances/i1/runsc/null-netns", run.display()),
                format!("umount {}/shm/x", run.display()),
                format!("umount {}/shm", run.display()),
                format!("umount {}/hugetlbfs", run.display()),
            ],
            "deepest first, after the units: {lines:?}"
        );
        assert_eq!(
            std::fs::read_to_string(sysfs.join("nr_hugepages")).unwrap(),
            "7",
            "the pages the daemon grew are handed back"
        );

        // A failed unmount stops the purge with the directory still there.
        std::fs::create_dir_all(&run).unwrap();
        let e = remove(&paths, &Rec::failing(&["umount"]), &purge()).unwrap_err();
        assert!(e.to_string().contains("umount"), "{e}");
        assert!(run.exists());

        // Nothing left to purge: the mount table isn't even read.
        std::fs::remove_dir_all(&run).unwrap();
        std::fs::remove_file(paths.path("proc/self/mountinfo")).unwrap();
        assert_eq!(
            remove(&paths, &Rec::default(), &purge()).unwrap(),
            RemoveReport::default()
        );
    }

    /// One that was started by hand in the usual directories, and one with other directories, which is seen
    /// before anything is stopped.
    #[test]
    fn purge_removes_nothing_under_a_daemon_that_runs() {
        use crate::store::{Daemon, Store};
        let (_d, paths) = installed();
        let (data, run) = (paths.path(STATE_DIR), paths.path(RUNTIME_DIR));
        mountinfo(&paths, "22 1 0:5 / /run rw - tmpfs tmpfs rw\n");
        for (daemon, stops) in [
            (Store::new(&data, &run), true),
            (Store::new(&paths.path("home2"), &paths.path("run2")), false),
        ] {
            let mut held = daemon.claim_host(&run, std::time::Duration::ZERO).unwrap();
            held.sign(&Daemon::new(1, &daemon, &daemon.run.join("propel.sock")));
            let r = Rec::default();
            let e = remove(&paths, &r, &purge()).unwrap_err();
            assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
            for part in [daemon.home.to_str().unwrap(), "is to be ended first"] {
                assert!(e.to_string().contains(part), "{e}");
            }
            assert_eq!(!r.lines().is_empty(), stops, "{:?}", r.lines());
            assert!(run.exists() && paths.path(LIB_DIR).exists() && paths.path(SERVICE_PATH).exists());
        }
        let rep = remove(&paths, &Rec::default(), &purge()).unwrap();
        assert!(!run.exists() && rep.purged.contains(&Path::new("/").join(RUNTIME_DIR)));
    }

    #[test]
    fn purge_never_touches_storage_that_isnt_propels() {
        let (_d, paths) = installed();
        let (data, run) = (paths.path(STATE_DIR), paths.path(RUNTIME_DIR));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(run.join("hot")).unwrap();
        let refused = |why: &str| {
            let r = Rec::default();
            let e = remove(&paths, &r, &purge()).unwrap_err();
            assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported, "{why}: {e}");
            assert!(
                r.lines().is_empty() && paths.path(SERVICE_PATH).exists(),
                "{why}: refused before anything is stopped or removed: {:?}",
                r.lines()
            );
            assert!(data.exists() && run.exists());
            e.to_string()
        };
        // No mount table to check against.
        let e = refused("no mountinfo");
        assert!(e.contains("can't be read"), "{e}");
        // A dedicated filesystem at /var/lib/propel.
        mountinfo(
            &paths,
            &format!("50 1 8:1 / {} rw - ext4 /dev/sdb1 rw\n", data.display()),
        );
        let e = refused("a mount point");
        assert!(
            e.contains("/var/lib/propel: a mount point (ext4 /dev/sdb1)"),
            "{e}"
        );
        // Someone else's mount inside /run/propel.
        mountinfo(
            &paths,
            &format!("51 1 0:51 / {}/hot rw - nfs server:/export rw\n", run.display()),
        );
        let e = refused("a foreign mount inside");
        assert!(e.contains("is mounted inside it"), "{e}");
        // /var/lib/propel a symlink to storage elsewhere.
        mountinfo(&paths, "");
        std::fs::remove_dir_all(&data).unwrap();
        let target = paths.path("srv/propel");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &data).unwrap();
        let e = refused("a symlink");
        assert!(e.contains("a symlink"), "{e}");
        assert!(target.exists());

        // /var/lib a symlink to other storage: the mount table lists what is inside
        // /var/lib/propel under its resolved path, and that is checked too.
        std::fs::remove_file(&data).unwrap();
        let lib = paths.path("var/lib");
        let moved = paths.path("srv/lib");
        std::fs::rename(&lib, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &lib).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let real = std::fs::canonicalize(&data).unwrap();
        mountinfo(
            &paths,
            &format!(
                "52 1 0:52 / {}/snapshots rw - nfs server:/export rw\n",
                real.display()
            ),
        );
        let e = refused("a foreign mount under the resolved path");
        assert!(e.contains("is mounted inside it"), "{e}");
        mountinfo(
            &paths,
            &format!("53 1 8:2 / {} rw - ext4 /dev/sdc1 rw\n", real.display()),
        );
        let e = refused("a mount point at the resolved path");
        assert!(e.contains("a mount point (ext4 /dev/sdc1)"), "{e}");
    }

    #[test]
    fn a_failed_stop_leaves_everything_in_place() {
        let (_d, paths) = installed();
        let e = remove(&paths, &Rec::failing(&["disable"]), &RemoveOptions::default()).unwrap_err();
        assert!(e.to_string().contains("disable"), "{e}");
        assert!(paths.path(SERVICE_PATH).exists() && paths.path(LIB_DIR).exists());
    }

    #[test]
    fn real_runner_reports_exit_status_and_spawn_errors() {
        assert!(RealRunner.run(&["true"]).is_ok());
        assert_eq!(RealRunner.output(&["echo", "active"]).unwrap(), "active\n");
        assert_eq!(Rec::default().output(&["systemctl", "show"]).unwrap(), "");
        let e = RealRunner.run(&["false"]).unwrap_err();
        assert!(e.to_string().contains("false failed"), "{e}");
        let e = RealRunner.run(&["propel-definitely-not-a-command"]).unwrap_err();
        assert_eq!(e.exit_code(), 8);
        assert!(
            e.to_string()
                .contains("`propel-definitely-not-a-command` is not installed"),
            "{e}"
        );
        // Present but not executable: an internal error naming it.
        let e = RealRunner.run(&["/etc/hosts"]).unwrap_err();
        assert!(e.to_string().contains("run /etc/hosts:"), "{e}");
        assert_eq!(
            SystemPaths::default().path("etc/group"),
            PathBuf::from("/etc/group")
        );
    }

    #[test]
    fn the_units_socket_is_the_default_run_dirs() {
        let file = Path::new("/").join(RUNTIME_DIR);
        assert_eq!(
            Path::new(DAEMON_SOCKET),
            file.join(crate::daemon::listen::SOCKET_FILE)
        );
    }
}
