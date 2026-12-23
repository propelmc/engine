//! The macOS Lima bridge (spec §5.5): the daemon runs in a Lima VM (`propel-vm`, under
//! `LIMA_HOME=~/.propel/lima`), and the client reaches it through Lima's forward of the API
//! socket to `~/.propel/lima/propel-vm/sock/propel.sock` — no SSH per command.
//!
//! Everything here is plain logic over the [`Limactl`] trait and the daemon's socket, so it runs
//! (and is tested) on any Unix; only [`crate::ctx::Ctx::from_env`] decides that a macOS build
//! uses it. What [`Bridge::ensure`] does before every command:
//!
//! 1. `GET /v1/health` on the forwarded socket;
//! 2. nothing answers: a stopped VM is started (`limactl start`, one status line on stderr), a
//!    running one is given time (and started again if it powers off meanwhile), then health
//!    again;
//! 3. the build-id handshake: a daemon of another build is upgraded in place when it holds no
//!    instance and no build (the embedded linux-aarch64 `propel-engine` is copied in and the
//!    service restarted), and is otherwise `version_mismatch` (exit 3) — except for the commands
//!    that drain it (`ls`, `kill`: [`Policy::Lenient`]).
//!
//! Steps 2–3 (and `setup`, and the `vm` commands that change the VM) run under
//! [`Bridge::lock`], so concurrent commands start the VM or upgrade its daemon once.
//!
//! A daemon that can't start (systemd gave up on `propel.service`: a crash loop ends in
//! `start-limit-hit`) isn't waited out: from [`Timing::diagnose`] on, the wait asks systemd
//! ([`DIAGNOSE_SCRIPT`]) and stops at a failed unit with its last journal lines and the repair,
//! `propel-engine vm upgrade --force` — which reinstalls without waiting for health first, starting
//! a stopped VM. The install script resets failed units before it restarts the service.
//!
//! The VM sleeps when unused: its daemon runs with `--idle-exit` and `--idle-poweroff` (a systemd
//! drop-in, [`IDLE_DROPIN`]), so after the idle timeout
//! ([`DEFAULT_IDLE_TIMEOUT`] unless set) with no instance,
//! build, disk tier or request it shuts down cleanly and powers the VM off, and macOS gets all of
//! its memory back. The next command starts it again. What only reads instances (`ls`, `kill`,
//! `ping`) never wakes a sleeping VM ([`Bridge::ensure_awake`]): nothing can run in a stopped one.
//!
//! Lima may miss that the VM is off: when macOS ends it with an error instead of a stop, Lima's host
//! agent lives on and `limactl list` says `Running` for good ([`ended_unnoticed`]). The bridge counts
//! such a VM as stopped, and ends the host agent on `vm stop` or before it starts the VM again
//! ([`VmBridge::reap_vm`]).
//!
//! SSH (`limactl copy` / `limactl shell`) happens only in `setup`, an upgrade, `vm shell` and
//! `vm config --idle-timeout`. Every `limactl` runs in `/`, never the caller's directory nor
//! `LIMA_HOME` (which need not exist yet).

pub use crate::bridge::DEFAULT_IDLE_TIMEOUT;
pub use crate::bridge::{
    DIAGNOSE_LIMIT, DIAGNOSE_SCRIPT, DaemonInfo, GUEST_BIN, GUEST_STAGING, GUEST_TOKEN, IdleTimeout,
    JOURNAL_MARK, MIN_IDLE_TIMEOUT, Payload, Policy, SetupReport, Timing, UnitState, VmBridge, VmStatus,
    parse_diagnosis, stderr_tail,
};
use crate::bridge::{Machine, boot_idle, idle_dropin_with, write_dropin};
use crate::client::Target;
use propel_core::daemon::listen::TOKEN_FILE;
use propel_core::digest::Sha256Hex;
use propel_core::macos::VmShape;
use propel_core::{PropelError, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The Lima instance.
pub const VM: &str = "propel-vm";
/// How a missing `limactl` is installed (the remedy that marks it missing).
pub const INSTALL_LIMA: &str = "brew install lima";
/// Where [`TEMPLATE`] forwards the daemon's token-authenticated TCP listener on the Mac: the
/// daemon's default `--http`, on the same port.
pub const API: &str = crate::cli::DEFAULT_HTTP;
/// The Lima template (spec §5.5); `@@CPUS@@`, `@@MEMORY_GIB@@` and `@@DISK_GIB@@` are filled by
/// [`render`].
pub const TEMPLATE: &str = include_str!("../../../lima/propel-vm.yaml.tmpl");
/// The extracted payload, under `~/.propel` (spec §2.1).
pub const PAYLOAD_FILE: &str = "bin/propel-linux-aarch64";
/// The rendered template, under `LIMA_HOME`.
pub const RENDERED: &str = "propel-vm.yaml";
/// The client-side lock that serialises starting the VM, upgrading its daemon and `setup`
/// between concurrent `propel-engine` commands, under `LIMA_HOME` (Lima skips dot files).
pub const BRIDGE_LOCK: &str = ".propel-bridge.lock";
/// The systemd drop-in inside the VM that sets the daemon's idle timeout ([`idle_dropin`]).
pub const IDLE_DROPIN: &str = "/etc/systemd/system/propel.service.d/lima-idle.conf";
/// The [`IDLE_DROPIN`] for `t`: it overrides the unit's `ExecStart` to add `--idle-exit T
/// --idle-poweroff`, or (`off`) records that there is no timeout, so an upgrade, which writes
/// the default only where no drop-in exists (or the earlier default does), keeps it. No `'` or
/// backtick: it travels in single quotes.
pub fn idle_dropin(t: IdleTimeout) -> String {
    idle_dropin_with(
        "# Written by propel on macOS; change it with: propel-engine vm config --idle-timeout DUR|off\n",
        "# Idle timeout off: propel-vm runs until propel-engine vm stop.\n",
        "# After {d} with no instance, build, disk tier or request, the daemon shuts down\n\
         # cleanly and powers propel-vm off; the next command starts it again.\n",
        " --idle-poweroff",
        t,
    )
}

/// Shell (as root) that writes [`idle_dropin`] in place, atomically.
pub fn write_idle(t: IdleTimeout) -> String {
    write_dropin(IDLE_DROPIN, &idle_dropin(t))
}

/// What `propel-engine vm config --idle-timeout` runs inside the VM, as root: the drop-in, then the
/// daemon restarted on it.
pub fn idle_script(t: IdleTimeout) -> String {
    format!(
        "set -e; {}; systemctl daemon-reload; {}; systemctl restart propel.service",
        write_idle(t),
        boot_idle(t)
    )
}

/// What runs inside the VM, as root, after the upload (`lima/install.sh`, which `cargo xtask
/// lima-dev` runs too): install the binary, write the default idle drop-in ([`idle_dropin`])
/// unless one exists, so a setting survives upgrades (one that still runs the pre-rename
/// `/usr/local/bin/propel serve` is pointed at [`GUEST_BIN`], its `--idle-exit` kept; one of a
/// version whose default was 30 minutes and that has those gets today's default, as it doesn't
/// say whether somebody asked for them), let the
/// binary install its runtime and systemd units (idempotent: seconds once installed), remove a
/// pre-rename `propel` and its `ppl` alias (only now: until `setup` rewrote the unit, it may name
/// the old binary), enable the daemon at boot if it wrote the default drop-in (only now: on a
/// fresh VM the unit exists only after `setup`), and restart the daemon on the new binary. Its
/// drop-in is [`write_idle`] and its enable [`boot_idle`] of the default, as a test checks.
pub const INSTALL_SCRIPT: &str = include_str!("../../../lima/install.sh");

/// The `aarch64-unknown-linux-musl` `propel-engine` this client installs into the Lima VM.
impl Payload {
    /// The Lima VM's: `env_unsupported` for a dev build without the payload: it has nothing to install.
    pub fn require(&self) -> Result<&'static [u8]> {
        if self.present() {
            Ok(self.bytes)
        } else {
            Err(PropelError::EnvUnsupported {
                message:
                    "this propel-engine is a dev build without the linux-aarch64 daemon the Lima VM runs"
                        .into(),
                remedy: Some("cargo xtask dist --target aarch64-apple-darwin".into()),
            })
        }
    }
}

/// The template with the VM's shape filled in.
pub fn render(s: VmShape) -> String {
    TEMPLATE
        .replace("@@CPUS@@", &s.cpus.to_string())
        .replace("@@MEMORY_GIB@@", &s.memory_gib.to_string())
        .replace("@@DISK_GIB@@", &s.disk_gib.to_string())
        .replace("@@NESTED@@", if s.nested { "true" } else { "false" })
}

/// Runs `limactl` (with `LIMA_HOME` set to Propel's).
pub trait Limactl: Send + Sync {
    /// `limactl ARGS` with its output captured: stdout on success, else an error carrying the
    /// tail of its stderr.
    fn run(&self, args: &[&str]) -> Result<String>;
    /// [`Limactl::run`], killed after `limit` (an SSH session into a stalled guest never ends).
    fn run_within(&self, args: &[&str], limit: Duration) -> Result<String> {
        let _ = limit;
        self.run(args)
    }
    /// `limactl ARGS` on this terminal (`vm shell`): its exit status.
    fn attach(&self, args: &[&str]) -> Result<i32>;
}

/// The real `limactl`.
#[derive(Debug, Clone)]
pub struct RealLimactl {
    /// `limactl`, found on `PATH`, unless a test names a stub.
    pub program: PathBuf,
    pub lima_home: PathBuf,
}

impl RealLimactl {
    /// `limactl ARGS` in `/`, never the caller's directory (one that is later removed, or
    /// unreadable, must not reach `limactl` or the shells it opens), nor `lima_home`: that need
    /// not exist yet (`doctor`, `ls`, `connect --no-start`, `uninstall` before any setup), and a
    /// missing working directory fails the spawn with the `NotFound` that means "no `limactl`".
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.program);
        c.args(args).env("LIMA_HOME", &self.lima_home).current_dir("/");
        c
    }

    fn spawn_error(&self, e: &std::io::Error) -> PropelError {
        if e.kind() == std::io::ErrorKind::NotFound {
            PropelError::EnvUnsupported {
                message: format!("{} is not installed (or not on PATH)", self.program.display()),
                remedy: Some(INSTALL_LIMA.into()),
            }
        } else {
            PropelError::Internal(format!("running {}: {e}", self.program.display()))
        }
    }
}

/// A finished `limactl ARGS`: its stdout on success, else an error with its stderr's tail.
fn finished(args: &[&str], out: std::process::Output) -> Result<String> {
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(PropelError::Internal(format!(
            "`limactl {}` failed ({}): {}",
            args.join(" "),
            out.status,
            stderr_tail(&out.stderr)
        )))
    }
}

impl Limactl for RealLimactl {
    fn run(&self, args: &[&str]) -> Result<String> {
        let out = self
            .command(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| self.spawn_error(&e))?;
        finished(args, out)
    }

    fn run_within(&self, args: &[&str], limit: Duration) -> Result<String> {
        let out = crate::bridge::output_within(
            self.command(args),
            limit,
            &format!("`limactl {}`", args.join(" ")),
            |e| self.spawn_error(e),
        )?;
        finished(args, out)
    }

    fn attach(&self, args: &[&str]) -> Result<i32> {
        let st = self.command(args).status().map_err(|e| self.spawn_error(&e))?;
        Ok(crate::bridge::exit_code(st))
    }
}

/// Lima's status of a VM that is off.
const STOPPED: &str = "Stopped";

/// One instance of `limactl list --json` (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimaInstance {
    pub name: String,
    /// `Running`, `Stopped`, `Broken`, …
    pub status: String,
    #[serde(default)]
    pub dir: Option<PathBuf>,
    #[serde(default)]
    pub vm_type: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub cpus: Option<u32>,
    /// Bytes.
    #[serde(default)]
    pub memory: Option<u64>,
    /// Bytes.
    #[serde(default)]
    pub disk: Option<u64>,
}

impl LimaInstance {
    pub fn running(&self) -> bool {
        self.status == "Running"
    }

    /// Stopped (by its idle timeout, `propel-engine vm stop` or a reboot of the Mac): nothing runs
    /// in it, so nothing can be listed or killed there.
    pub fn asleep(&self) -> bool {
        self.status == STOPPED
    }
}

/// `name` in `limactl list --json` output, if listed. (`limactl list --json NAME` fails for an
/// unknown name, so the bridge lists everything and picks.)
pub fn parse_list(text: &str, name: &str) -> Result<Option<LimaInstance>> {
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let i: LimaInstance = serde_json::from_str(l)
            .map_err(|e| PropelError::Internal(format!("`limactl list --json`: {e}: {l:.120}")))?;
        if i.name == name {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// What Lima's host agent logs when Virtualization.framework ends a VM with an error (`[VZ] - vm
/// state change: ...`), which it does now and then as the guest powers off. The state is final, but
/// Lima 2.3.1 only logs it: the agent stays, and the VM is listed as running.
const VZ_ERROR_STATE: &str = "VirtualMachineStateError";

/// Whether the VM in instance directory `dir` ended without Lima noticing: its host agent is still
/// there (`ha.pid`) and has logged [`VZ_ERROR_STATE`]. Each start begins the log anew.
pub fn ended_unnoticed(dir: &Path) -> bool {
    use std::io::BufRead;
    if !dir.join("ha.pid").is_file() {
        return false;
    }
    let Ok(log) = std::fs::File::open(dir.join("ha.stderr.log")) else {
        return false;
    };
    std::io::BufReader::new(log)
        .split(b'\n')
        .map_while(std::result::Result::ok)
        .any(|l| String::from_utf8_lossy(&l).contains(VZ_ERROR_STATE))
}

/// Why the daemon in `propel-vm` will not answer, if systemd says so
/// ([`crate::bridge::failure_message_in`]).
pub fn failure_message(units: &[UnitState], journal: &[String]) -> Option<String> {
    crate::bridge::failure_message_in(VM, units, journal)
}

/// The bridge: where the VM lives and how to reach it.
#[derive(Clone)]
pub struct Bridge {
    /// `~/.propel`.
    pub home: PathBuf,
    /// `~/.propel/lima`.
    pub lima_home: PathBuf,
    /// The forwarded API socket.
    pub socket: PathBuf,
    pub limactl: Arc<dyn Limactl>,
    pub payload: Payload,
    /// This client's build id (what the daemon must report).
    pub build_id: String,
    pub timing: Timing,
}

impl std::fmt::Debug for Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bridge")
            .field("lima_home", &self.lima_home)
            .field("socket", &self.socket)
            .field("payload", &self.payload.sha256)
            .field("build_id", &self.build_id)
            .finish_non_exhaustive()
    }
}

/// The progress line of an upgrade from build `from` (`None`: a daemon that doesn't answer) to
/// `to`: a spinner phase on a terminal (`⠋ Upgrading the propel daemon in propel-vm (build A →
/// B) 14.2s`) while `propel-engine --quiet setup` rebuilds the runtime and the daemon restarts.
pub fn upgrading(from: Option<&str>, to: &str) -> String {
    crate::bridge::upgrading_in(VM, from, to)
}

impl LimaInstance {
    /// What the bridge's flows see of it.
    pub fn machine(&self) -> Machine {
        Machine {
            status: self.status.to_ascii_lowercase(),
            running: self.running(),
            asleep: self.asleep(),
            cpus: self.cpus,
            memory: self.memory,
            disk: self.disk,
        }
    }
}

/// The macOS bridge's name for [`Bridge`].
pub type LimaBridge = Bridge;

impl Bridge {
    /// The bridge under `home` (`~/.propel`), with the real `limactl` and payload.
    pub fn real(home: &Path, build_id: &str) -> Bridge {
        let lima_home = home.join("lima");
        Bridge::new(
            home,
            Arc::new(RealLimactl {
                program: PathBuf::from("limactl"),
                lima_home: lima_home.clone(),
            }),
            Payload::embedded(),
            build_id,
        )
    }

    pub fn new(home: &Path, limactl: Arc<dyn Limactl>, payload: Payload, build_id: &str) -> Bridge {
        let lima_home = home.join("lima");
        Bridge {
            socket: lima_home
                .join(VM)
                .join("sock")
                .join(propel_core::daemon::listen::SOCKET_FILE),
            home: home.to_path_buf(),
            lima_home,
            limactl,
            payload,
            build_id: build_id.to_owned(),
            timing: Timing::default(),
        }
    }

    /// `propel-vm` as Lima lists it, if it exists; one that [`ended_unnoticed`] is `Stopped`.
    pub fn instance(&self) -> Result<Option<LimaInstance>> {
        let mut i = parse_list(&self.limactl.run(&["list", "--json"])?, VM)?;
        if let Some(i) = i.as_mut().filter(|i| i.running())
            && self.ended_unnoticed()
        {
            i.status = STOPPED.to_owned();
        }
        Ok(i)
    }

    fn ended_unnoticed(&self) -> bool {
        ended_unnoticed(&self.lima_home.join(VM))
    }

    /// Writes the payload to `~/.propel/bin/propel-linux-aarch64` (unless it is already there).
    pub fn extract(&self) -> Result<PathBuf> {
        let bytes = self.payload.require()?;
        let p = self.home.join(PAYLOAD_FILE);
        let current = std::fs::read(&p).is_ok_and(|b| Sha256Hex::of(&b) == Sha256Hex::of(bytes));
        if !current {
            propel_core::fsx::write_atomic(&p, bytes, 0o755)?;
        }
        Ok(p)
    }
}

impl VmBridge for Bridge {
    fn name(&self) -> &'static str {
        VM
    }

    fn kind(&self) -> &'static str {
        "Lima VM"
    }

    fn tool(&self) -> &'static str {
        "Lima"
    }

    fn starting(&self) -> String {
        format!("Starting {VM} (Lima, ~10–20 s)…")
    }

    fn build_id(&self) -> &str {
        &self.build_id
    }

    fn timing(&self) -> Timing {
        self.timing
    }

    fn payload(&self) -> Payload {
        self.payload
    }

    fn require_payload(&self) -> Result<&'static [u8]> {
        self.payload.require()
    }

    fn arch(&self) -> &'static str {
        "linux-aarch64"
    }

    fn dist_target(&self) -> &'static str {
        "aarch64-apple-darwin"
    }

    fn memory_hint(&self) -> &'static str {
        crate::MAC_MEMORY_HINT
    }

    fn dev_daemon_hint(&self) -> &'static str {
        " (or `cargo xtask lima-dev` for the daemon)"
    }

    fn endpoint(&self) -> Target {
        Target::Unix(self.socket.clone())
    }

    fn lock_path(&self) -> PathBuf {
        self.lima_home.join(BRIDGE_LOCK)
    }

    fn token_path(&self) -> PathBuf {
        self.home.join(TOKEN_FILE)
    }

    fn api_url(&self) -> String {
        format!("http://{API}")
    }

    /// Lima's state in `LIMA_HOME` (`~/.propel/lima`) besides the deleted VM: the entries Lima
    /// reserves (`_config` with its SSH keys, `_disks`, `_networks`: names starting with `_`,
    /// which no instance may take) and what is left of the VM's directory. Nothing else in it: the
    /// bridge's lock stays (held, and never unlinked), and so does whatever a `PROPEL_HOME` of the
    /// user's choosing put there.
    fn purge_state(&self) -> Result<Vec<PathBuf>> {
        let Ok(rd) = std::fs::read_dir(&self.lima_home) else {
            return Ok(Vec::new());
        };
        let mut names: Vec<_> = rd
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with('_') || n == VM)
            .collect();
        names.sort();
        let mut removed = Vec::new();
        for n in names {
            let p = self.lima_home.join(n);
            propel_core::fsx::remove_any(&p)?;
            removed.push(p);
        }
        Ok(removed)
    }

    /// `limactl` missing ([`RealLimactl`]'s spawn error).
    fn tool_missing(&self, e: &PropelError) -> bool {
        matches!(e, PropelError::EnvUnsupported { remedy: Some(r), .. } if r == INSTALL_LIMA)
    }

    fn machine(&self) -> Result<Option<Machine>> {
        Ok(self.instance()?.as_ref().map(LimaInstance::machine))
    }

    fn start_vm(&self) -> Result<()> {
        self.reap_vm()?;
        self.limactl.run(&["start", "--tty=false", VM]).map(drop)
    }

    fn stop_vm(&self) -> Result<()> {
        self.limactl.run(&["stop", VM]).map(drop)
    }

    /// Ends what is left of a VM that [`ended_unnoticed`] (Lima's host agent): until then Lima
    /// neither starts nor edits it.
    fn reap_vm(&self) -> Result<()> {
        if self.ended_unnoticed() {
            self.limactl.run(&["stop", "--force", VM])?;
        }
        Ok(())
    }

    fn delete_vm(&self) -> Result<()> {
        self.limactl.run(&["delete", "--force", VM]).map(drop)
    }

    fn local_files(&self) -> Vec<PathBuf> {
        vec![
            self.token_path(),
            self.home.join(PAYLOAD_FILE),
            self.lima_home.join(RENDERED),
        ]
    }

    fn shell(&self, command: &[String]) -> Result<()> {
        let mut args = vec!["shell", "--workdir", "/", VM];
        args.extend(command.iter().map(String::as_str));
        crate::exit_with(self.limactl.attach(&args)?);
        Ok(())
    }

    /// Lima changes a stopped VM, so an idle running one is stopped first and starts again with
    /// the next command; its disk only grows.
    fn reshape(
        &self,
        m: &Machine,
        cpus: Option<u32>,
        memory: Option<u32>,
        disk: Option<u32>,
        say: &mut dyn FnMut(&str),
    ) -> Result<()> {
        let current = m.disk.map(|d| d >> 30);
        if let (Some(want), Some(have)) = (disk, current)
            && u64::from(want) < have
        {
            return Err(PropelError::InvalidArgument(format!(
                "{VM}'s disk is {have} GiB and Lima disks only grow: --disk {want} is too small"
            )));
        }
        let values: Vec<(&str, String)> = [("--cpus", cpus), ("--memory", memory), ("--disk", disk)]
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v.to_string())))
            .collect();
        let mut args = vec!["edit", "--tty=false", VM];
        for (k, v) in &values {
            args.push(k);
            args.push(v);
        }
        if m.running {
            if let Some(what) = crate::vm::busy(self) {
                return Err(PropelError::InvalidArgument(format!(
                    "{VM} runs {what}; Lima changes a stopped VM, and stopping it ends them: let them finish or `propel-engine kill --all`, then this again"
                )));
            }
            say(&format!("Stopping {VM} to reconfigure it…"));
            self.limactl.run(&["stop", VM])?;
        }
        self.reap_vm()?;
        say(&format!(
            "Reconfiguring {VM} (it starts again with the next command)…"
        ));
        self.limactl.run(&args).map(drop)
    }

    /// Sets the VM's idle timeout ([`idle_script`]: one SSH session) and restarts its daemon
    /// on it. The VM must run.
    fn set_idle_timeout(&self, t: IdleTimeout) -> Result<()> {
        self.limactl
            .run(&["shell", "--workdir", "/", VM, "sudo", "sh", "-c", &idle_script(t)])
            .map(drop)
    }

    /// [`DIAGNOSE_SCRIPT`] in the VM (one SSH session).
    fn diagnose(&self) -> Option<String> {
        self.limactl
            .run_within(
                &["shell", "--workdir", "/", VM, "sudo", "sh", "-c", DIAGNOSE_SCRIPT],
                DIAGNOSE_LIMIT,
            )
            .ok()
    }

    /// Copies the payload in and runs [`INSTALL_SCRIPT`]: two SSH sessions.
    fn install(&self) -> Result<()> {
        let bin = self.extract()?;
        // `limactl copy` reads an argument with a `:` as `INSTANCE:PATH`.
        let bin = bin.to_str().filter(|b| !b.contains(':')).ok_or_else(|| {
            PropelError::InvalidArgument(format!(
                "{}: limactl copy needs a UTF-8 path without ':' (set PROPEL_HOME elsewhere)",
                bin.display()
            ))
        })?;
        self.limactl
            .run(&["copy", bin, &format!("{VM}:{GUEST_STAGING}")])?;
        self.limactl
            .run(&["shell", "--workdir", "/", VM, "sudo", "sh", "-c", INSTALL_SCRIPT])?;
        Ok(())
    }

    /// Copies the daemon's API token to `~/.propel/api-token` (0600), for
    /// `http://127.0.0.1:7171` clients (spec §5.2).
    fn mirror_token(&self) -> Result<PathBuf> {
        let t = self
            .limactl
            .run(&["shell", "--workdir", "/", VM, "sudo", "cat", GUEST_TOKEN])?;
        let t = t.trim();
        if t.is_empty() {
            return Err(PropelError::Internal(format!("{VM}:{GUEST_TOKEN} is empty")));
        }
        let p = self.token_path();
        propel_core::fsx::write_atomic(&p, format!("{t}\n").as_bytes(), 0o600)?;
        Ok(p)
    }

    fn status_of(&self, m: Option<&Machine>) -> VmStatus {
        VmStatus {
            lima_home: Some(self.lima_home.clone()),
            socket: Some(self.socket.clone()),
            ..crate::bridge::base_status(VM, m)
        }
    }

    /// `propel-engine setup` on macOS (spec §5.5 step 1): create and start `propel-vm`, install
    /// this build's daemon in it (with the default idle timeout), wait for the forwarded socket,
    /// mirror the token. A second run with everything in place changes nothing (one `limactl
    /// list`, one health request).
    fn setup(&self, shape: VmShape, force: bool, say: &mut dyn FnMut(&str)) -> Result<SetupReport> {
        let t0 = Instant::now();
        self.payload.require()?;
        let _lock = self.lock()?;
        let (mut created, mut started) = (false, false);
        let inst = match self.instance()? {
            Some(i) => i,
            None => {
                say(&format!(
                    "Creating {VM} ({} CPUs, {} GiB memory, {} GiB disk; Ubuntu 24.04, downloaded once)…",
                    shape.cpus, shape.memory_gib, shape.disk_gib
                ));
                let yaml = self.lima_home.join(RENDERED);
                propel_core::fsx::write_atomic(&yaml, render(shape).as_bytes(), 0o644)?;
                let y = yaml.to_str().ok_or_else(|| {
                    PropelError::InvalidArgument(format!("{}: not a UTF-8 path", yaml.display()))
                })?;
                self.limactl.run(&["create", "--tty=false", "--name", VM, y])?;
                created = true;
                self.instance()?.ok_or_else(|| {
                    PropelError::Internal(format!("`limactl create` succeeded but {VM} isn't listed"))
                })?
            }
        };
        if !inst.running() {
            say(&format!("Starting {VM}…"));
            self.start_vm()?;
            started = true;
        }
        let token = self.token_path();
        // A mirrored token means a daemon was installed: one the VM just started gets time to
        // answer (its socket forward comes up after `limactl start` returns).
        let current = !force
            && token.is_file()
            && if started {
                self.wait_healthy()
            } else {
                self.health()
            }
            .is_ok_and(|h| self.current(&h));
        if !current {
            say(&format!(
                "Installing propel-engine {} and its runtime in {VM} (the first time downloads ~300 MiB)…",
                self.build_id
            ));
            self.install()?;
            let h = match self.wait_healthy() {
                Ok(h) => h,
                // The first boot's provision adds the Lima user to `propel` after Lima's SSH
                // forward of the socket may already have connected: a restart picks it up.
                Err(_) => {
                    say(&format!(
                        "Restarting {VM} so the socket forward joins the propel group…"
                    ));
                    self.limactl.run(&["stop", VM])?;
                    self.start_vm()?;
                    self.wait_healthy()?
                }
            };
            self.verify(h)?;
            self.mirror_token()?;
        }
        Ok(SetupReport {
            schema: "propel.setup/v1",
            platform: "macos",
            created,
            started,
            installed: !current,
            build_id: self.build_id.clone(),
            token,
            vm: self.status()?,
            elapsed_ms: crate::bridge::elapsed_ms(t0),
        })
    }
}

#[cfg(all(test, unix))]
mod tests;
