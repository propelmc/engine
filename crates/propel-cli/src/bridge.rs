//! The bridge to a Linux daemon that runs in a VM (spec §5.5, §5.6): the macOS Lima bridge
//! ([`crate::lima`], `propel-vm`) and the Windows WSL2 bridge ([`crate::wsl`], the `propel`
//! distro) share everything but the VM itself.
//!
//! [`VmBridge`] is that split: each platform supplies its primitives (list, start, stop and
//! delete the VM, install a daemon into it, run a script in it as root, mirror its token, where
//! the API is), and the trait's provided methods are the flows every daemon command goes through
//! ([`VmBridge::ensure`]):
//!
//! 1. `GET /v1/health` on the bridge's endpoint;
//! 2. nothing answers: a stopped VM is started (one status line), a running one is given time
//!    (and started again if it stops meanwhile), then health again — and from
//!    [`Timing::diagnose`] on, systemd is asked whether the daemon failed ([`DIAGNOSE_SCRIPT`]),
//!    which ends the wait with its last journal lines;
//! 3. the build-id handshake: a daemon of another build is upgraded in place when it holds no
//!    instance and no build (the embedded Linux `propel-engine` is installed and the service
//!    restarted), and is otherwise `version_mismatch` (exit 3) — except for the commands that
//!    drain it (`ls`, `kill`: [`Policy::Lenient`]).
//!
//! Steps 2–3 run under [`VmBridge::lock`], so concurrent commands start the VM or upgrade its
//! daemon once. What only reads instances (`ls`, `kill`, `ping`) never wakes a sleeping VM
//! ([`VmBridge::ensure_awake`]), and `connect --no-start` changes nothing at all
//! ([`VmBridge::probe`]: no lock, no start, no upgrade, no token mirrored).
//!
//! Whether the daemon is busy is its own answer (`Health.busy`, [`Health::is_busy`]), the same
//! one that keeps it from idling out.

use crate::client::{Client, Target};
use propel_core::duration::HumanDuration;
use propel_core::macos::VmShape;
use propel_core::{PropelError, Result};
use propel_proto::ErrorCode;
use propel_proto::api::Health;
use serde::Serialize;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long the VM stays up unused by default: across a short break, yet all of the host's
/// memory is back soon after walking away. The VM keeps what it once used until it stops, and its
/// daemon has dropped the idle hot tiers by then ([`propel_core::daemon::keeper::IDLE_FOR`]), so a
/// longer one would save little more than the VM's own start.
pub const DEFAULT_IDLE_TIMEOUT: HumanDuration = HumanDuration::from_secs(15 * 60);
/// The shortest idle timeout `propel-engine vm config` accepts: below it the VM would stop between
/// two commands.
pub const MIN_IDLE_TIMEOUT: HumanDuration = HumanDuration::from_secs(60);

/// How long the VM's daemon waits, unused, before it shuts down (and the VM with it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleTimeout {
    /// Never: the VM runs until `propel-engine vm stop`.
    Off,
    After(HumanDuration),
}

impl Default for IdleTimeout {
    fn default() -> Self {
        IdleTimeout::After(DEFAULT_IDLE_TIMEOUT)
    }
}

impl std::fmt::Display for IdleTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IdleTimeout::Off => f.write_str("off"),
            IdleTimeout::After(d) => d.fmt(f),
        }
    }
}

impl std::str::FromStr for IdleTimeout {
    type Err = String;

    /// `off` (or `0`), else a duration of at least [`MIN_IDLE_TIMEOUT`] (`15m`, `2h`).
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        if s.eq_ignore_ascii_case("off") || s == "0" {
            return Ok(IdleTimeout::Off);
        }
        let d: HumanDuration = s.parse().map_err(|e| format!("{e} (or `off`)"))?;
        if d.as_millis() == 0 {
            return Ok(IdleTimeout::Off);
        }
        if d < MIN_IDLE_TIMEOUT {
            return Err(format!(
                "{s:?}: at least {MIN_IDLE_TIMEOUT} (or `off`), so the VM stays up between commands"
            ));
        }
        Ok(IdleTimeout::After(d))
    }
}

/// The systemd drop-in that sets the daemon's idle timeout, for `t`: it overrides the unit's
/// `ExecStart` to add `--idle-exit T` (and `extra`), or (`off`) records that there is no
/// timeout, so an upgrade, which writes the default only where no drop-in exists (or the earlier
/// default does), keeps it. No `'` or backtick: it travels in single quotes.
pub fn idle_dropin_with(head: &str, off: &str, after: &str, extra: &str, t: IdleTimeout) -> String {
    match t {
        IdleTimeout::Off => format!("{head}{off}"),
        IdleTimeout::After(d) => format!(
            "{head}{after}[Service]\nExecStart=\nExecStart={GUEST_BIN} serve --idle-exit {d}{extra}\n",
            after = after.replace("{d}", &d.to_string())
        ),
    }
}

/// Shell (as root) that writes `dropin` at `path` atomically.
pub fn write_dropin(path: &str, dropin: &str) -> String {
    let lines: Vec<String> = dropin.lines().map(|l| format!("'{l}'")).collect();
    format!(
        "mkdir -p {dir}; printf '%s\\n' {lines} > {path}.new; mv {path}.new {path}",
        dir = path.rsplit_once('/').map_or("/", |(d, _)| d),
        lines = lines.join(" ")
    )
}

/// Shell (as root) that makes the daemon start at boot when there is a timeout (so a VM booted
/// by anything sleeps again when unused) or only on demand when there is none. The unit must
/// exist: `propel-engine setup` writes it.
pub fn boot_idle(t: IdleTimeout) -> &'static str {
    match t {
        IdleTimeout::Off => "systemctl disable --quiet propel.service",
        IdleTimeout::After(_) => "systemctl enable --quiet propel.service",
    }
}

/// Where the daemon binary goes inside the VM (the systemd unit runs it).
pub const GUEST_BIN: &str = "/usr/local/bin/propel-engine";
/// The upload's staging path inside the VM.
pub const GUEST_STAGING: &str = "/tmp/propel-engine.new";
/// The daemon's API token inside the VM.
pub const GUEST_TOKEN: &str = "/var/lib/propel/api-token";

/// Whether a daemon of another build may be replaced under a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Upgrade an idle daemon; refuse a busy one (`version_mismatch`).
    Strict,
    /// Upgrade an idle daemon; talk to a busy one anyway (with a warning), so its instances can
    /// be listed and killed.
    Lenient,
}

/// What a command does about a daemon that answered, in a VM or on this Mac ([`verdict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It is as it should be.
    Current,
    /// It isn't, and nothing is lost if it goes.
    Replace,
    /// It isn't and stays, but the command only reads or ends what it runs.
    Drain,
    Refuse,
}

/// The verdict on the daemon that answered `h`: `current` if it is of this build, and `replaceable` if this
/// build has one to take its place.
pub fn verdict(h: &Health, current: bool, replaceable: bool, policy: Policy) -> Verdict {
    if current {
        Verdict::Current
    } else if !h.is_busy() && replaceable {
        Verdict::Replace
    } else if policy == Policy::Lenient && h.api == propel_proto::API_VERSION {
        Verdict::Drain
    } else {
        Verdict::Refuse
    }
}

/// How long the bridge waits for things.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Between health polls.
    pub poll: Duration,
    /// One health request.
    pub probe: Duration,
    /// For the daemon to answer once the VM runs (boot, socket forward, socket activation).
    pub ready: Duration,
    /// How long health may go unanswered before systemd is asked whether the daemon failed
    /// ([`VmBridge::failed_daemon`], one session in the VM), and how often again after that: a
    /// daemon systemd gave up on never answers, so the wait ends then instead of after `ready`.
    pub diagnose: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            poll: Duration::from_millis(250),
            probe: Duration::from_secs(5),
            ready: Duration::from_secs(120),
            diagnose: Duration::from_secs(5),
        }
    }
}

/// What [`VmBridge::failed_daemon`] runs inside the VM, as root: the daemon's units' states,
/// then the last lines of its log, behind [`JOURNAL_MARK`]. Read-only.
pub const DIAGNOSE_SCRIPT: &str = "systemctl show -p Id -p ActiveState -p Result propel.service propel.socket; \
     echo '--- journal'; journalctl -q -u propel.service -n 10 --no-pager -o cat";
/// How long [`DIAGNOSE_SCRIPT`]'s session may take: a stalled guest never answers it.
pub const DIAGNOSE_LIMIT: Duration = Duration::from_secs(15);
/// The line between [`DIAGNOSE_SCRIPT`]'s unit states and its log lines.
pub const JOURNAL_MARK: &str = "--- journal";

/// A systemd unit as `systemctl show -p Id -p ActiveState -p Result` prints it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitState {
    pub id: String,
    /// `active`, `activating`, `failed`, …
    pub active: String,
    /// `success`, `exit-code`, `start-limit-hit`, `service-start-limit-hit`, …
    pub result: String,
}

/// [`DIAGNOSE_SCRIPT`]'s output: the units (blank-line separated `KEY=value` blocks), and the
/// log lines after [`JOURNAL_MARK`].
pub fn parse_diagnosis(text: &str) -> (Vec<UnitState>, Vec<String>) {
    let (units, journal) = text.split_once(JOURNAL_MARK).unwrap_or((text, ""));
    let mut v: Vec<UnitState> = Vec::new();
    let mut cur = UnitState::default();
    for l in units.lines().map(str::trim).chain([""]) {
        match l.split_once('=') {
            Some(("Id", x)) => cur.id = x.to_owned(),
            Some(("ActiveState", x)) => cur.active = x.to_owned(),
            Some(("Result", x)) => cur.result = x.to_owned(),
            _ if l.is_empty() && cur != UnitState::default() => v.push(std::mem::take(&mut cur)),
            _ => {}
        }
    }
    let journal = journal
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect();
    (v, journal)
}

/// Why the daemon in VM `vm` will not answer, if systemd says so: every failed unit with its
/// result, and the log's last lines. `None` while nothing failed (it may be starting up, or
/// restarting), or while `propel.socket` still listens: the next connection starts the service
/// again, and a service systemd gave up on fails the socket then.
pub fn failure_message_in(vm: &str, units: &[UnitState], journal: &[String]) -> Option<String> {
    if units
        .iter()
        .any(|u| u.id == "propel.socket" && u.active == "active")
    {
        return None;
    }
    let failed: Vec<String> = units
        .iter()
        .filter(|u| u.active == "failed")
        .map(|u| format!("{} failed ({})", u.id, u.result))
        .collect();
    if failed.is_empty() {
        return None;
    }
    let mut m = format!("{} in {vm}", failed.join(", "));
    if journal.is_empty() {
        m.push_str("; it logged nothing");
    } else {
        m.push_str("; its last log lines:");
        for l in journal {
            m.push_str("\n    ");
            m.push_str(l);
        }
    }
    Some(m)
}

/// The last few lines of a command's stderr, joined.
pub fn stderr_tail(stderr: &[u8]) -> String {
    tail_of(&String::from_utf8_lossy(stderr))
}

/// The last few non-empty lines of `text`, joined.
pub fn tail_of(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(4)..];
    if tail.is_empty() {
        "no output".to_owned()
    } else {
        tail.join(" / ")
    }
}

/// The progress line of an upgrade of the daemon in `vm` from build `from` (`None`: a daemon
/// that doesn't answer) to `to`: a spinner phase on a terminal while `propel-engine --quiet setup`
/// rebuilds the runtime and the daemon restarts.
pub fn upgrading_in(vm: &str, from: Option<&str>, to: &str) -> String {
    match from {
        Some(from) => format!("Upgrading the propel daemon in {vm} (build {from} → {to})…"),
        None => format!("Reinstalling the propel daemon in {vm} (build {to})…"),
    }
}

/// The Linux `propel-engine` a client installs into its VM (`aarch64` for Lima, `x86_64` for WSL).
#[derive(Debug, Clone, Copy)]
pub struct Payload {
    pub bytes: &'static [u8],
    /// Its sha256, computed at build time; `None` for the zero-byte stub.
    pub sha256: Option<&'static str>,
}

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/linux_payload.rs"));
}

impl Payload {
    /// The `aarch64` one the Lima bridge installs (`PROPEL_LINUX_AARCH64`), or the stub.
    pub fn embedded() -> Payload {
        Payload {
            bytes: embedded::LINUX_AARCH64,
            sha256: embedded::LINUX_AARCH64_SHA256,
        }
    }

    /// The `x86_64` one the WSL2 bridge installs (`PROPEL_LINUX_X86_64`), or the stub.
    pub fn embedded_x86_64() -> Payload {
        Payload {
            bytes: embedded::LINUX_X86_64,
            sha256: embedded::LINUX_X86_64_SHA256,
        }
    }

    pub fn present(&self) -> bool {
        !self.bytes.is_empty()
    }
}

/// The VM as its platform lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    /// The platform's own word for its state, lower case (`running`, `stopped`, `broken`, …).
    pub status: String,
    pub running: bool,
    /// Stopped (by its idle timeout, `propel-engine vm stop` or a reboot of the host): nothing runs
    /// in it, so nothing can be listed or killed there.
    pub asleep: bool,
    pub cpus: Option<u32>,
    /// Bytes.
    pub memory: Option<u64>,
    /// Bytes.
    pub disk: Option<u64>,
}

/// The daemon's side of `vm status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DaemonInfo {
    pub version: String,
    pub build_id: String,
    /// Its build is this client's.
    pub current: bool,
    pub instances: u32,
    pub prepares_in_flight: u32,
    /// What runs instances in the VM (`firecracker`: KVM works in it; `gvisor`: no KVM). Shown
    /// by the WSL bridge, where nested virtualization is the user's switch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

/// `propel-engine vm status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VmStatus {
    pub name: &'static str,
    /// `absent` (not set up), else the platform's status in lower case (`running`, `stopped`, …).
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_gib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u64>,
    /// Lima's home (macOS).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lima_home: Option<PathBuf>,
    /// The forwarded API socket (macOS).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    /// Where the distro's disk lives (Windows).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distro_dir: Option<PathBuf>,
    /// The API over WSL's localhost forwarding (Windows).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// The daemon, when the VM runs and it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon: Option<DaemonInfo>,
    /// Why a running VM's daemon didn't answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_error: Option<String>,
}

/// `propel-engine setup` on macOS and Windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupReport {
    pub schema: &'static str,
    pub platform: &'static str,
    /// The VM was created by this run.
    pub created: bool,
    /// It was started by this run.
    pub started: bool,
    /// This build's daemon was installed into it by this run (`false`: it already ran it).
    pub installed: bool,
    pub build_id: String,
    /// The mirrored API token for `http://127.0.0.1:7171`.
    pub token: PathBuf,
    pub vm: VmStatus,
    pub elapsed_ms: u64,
}

fn gib(bytes: Option<u64>) -> Option<u64> {
    bytes.map(|b| b >> 30)
}

/// A bridge: the VM the daemon runs in and how to reach it. The required methods are the
/// platform's; the provided ones are the flows above, the same on every platform.
pub trait VmBridge: Send + Sync + std::fmt::Debug {
    /// The VM's name (`propel-vm`, `propel`).
    fn name(&self) -> &'static str;
    /// What it is, for humans (`Lima VM`, `WSL distro`).
    fn kind(&self) -> &'static str;
    /// The prerequisite tool, for doctor's rows (`Lima`, `WSL`).
    fn tool(&self) -> &'static str;
    /// The phase shown while a stopped VM starts.
    fn starting(&self) -> String;
    /// This client's build id (what the daemon must report).
    fn build_id(&self) -> &str;
    fn timing(&self) -> Timing;
    /// The embedded Linux daemon.
    fn payload(&self) -> Payload;
    /// The payload's architecture, as its file is named (`linux-aarch64`, `linux-x86_64`).
    fn arch(&self) -> &'static str;
    /// The `cargo xtask dist --target` that embeds a daemon in this client.
    fn dist_target(&self) -> &'static str;
    /// What to suggest when the daemon runs out of memory for another instance.
    fn memory_hint(&self) -> &'static str;
    /// What the VM does once its daemon idles out (`power off`; WSL stops its distro).
    fn idle_end(&self) -> &'static str {
        "power off"
    }
    /// A dev-only way to install a daemon by hand, if any (` (or …)`).
    fn dev_daemon_hint(&self) -> &'static str {
        ""
    }
    /// Where the daemon's API is reached from this host.
    fn endpoint(&self) -> Target;
    /// The `host` of a [`PropelError::DaemonUnreachable`] (the endpoint, without a token).
    fn host(&self) -> String {
        self.endpoint().to_string()
    }
    /// The bridge's client-side lock file ([`VmBridge::lock`]).
    fn lock_path(&self) -> PathBuf;
    /// Where [`VmBridge::mirror_token`] puts the daemon's API token on this host.
    fn token_path(&self) -> PathBuf;
    /// The daemon's token-authenticated TCP API as this host reaches it
    /// (`http://127.0.0.1:7171`): what `propel-engine connect` hands to clients.
    fn api_url(&self) -> String;
    /// Removes what this client keeps for the VM beyond [`VmBridge::local_files`] (Lima's state,
    /// the rootfs download), once the VM is deleted (`uninstall --purge`): only what Propel
    /// created, never a directory of the user's with what else is in it. What it removed.
    fn purge_state(&self) -> Result<Vec<PathBuf>>;
    /// The VM as the platform lists it, if it exists (no side effects).
    fn machine(&self) -> Result<Option<Machine>>;
    /// Whether the VM can exist without the bridge's home ([`VmBridge::lock_path`]'s directory):
    /// a WSL distro is registered machine-wide, a Lima VM lives in Lima's home.
    fn vm_outlives_home(&self) -> bool {
        false
    }
    /// Whether `e` (from [`VmBridge::machine`]) says the platform's tool (`limactl`, `wsl.exe`)
    /// isn't installed: then no VM can be reached, or exist as this client set it up.
    fn tool_missing(&self, e: &PropelError) -> bool;
    /// Starts a stopped VM.
    fn start_vm(&self) -> Result<()>;
    /// Stops a running VM (its instances end with it).
    fn stop_vm(&self) -> Result<()>;
    /// Ends what the platform still runs for a VM that is off (a no-op where nothing can be left).
    fn reap_vm(&self) -> Result<()> {
        Ok(())
    }
    /// Deletes the VM with everything in it.
    fn delete_vm(&self) -> Result<()>;
    /// What this client keeps for the VM on the host (removed by `vm destroy`).
    fn local_files(&self) -> Vec<PathBuf>;
    /// A shell (or `command`) in the running VM, on this terminal.
    fn shell(&self, command: &[String]) -> Result<()>;
    /// A new CPU / memory / disk shape for the VM.
    fn reshape(
        &self,
        m: &Machine,
        cpus: Option<u32>,
        memory: Option<u32>,
        disk: Option<u32>,
        say: &mut dyn FnMut(&str),
    ) -> Result<()>;
    /// Sets the daemon's idle timeout inside the running VM and restarts it on it.
    fn set_idle_timeout(&self, t: IdleTimeout) -> Result<()>;
    /// Runs [`DIAGNOSE_SCRIPT`] in the VM (bounded by [`DIAGNOSE_LIMIT`]); `None` when it can't
    /// be asked.
    fn diagnose(&self) -> Option<String>;
    /// Puts the payload into the VM and runs the install script (binary, idle drop-in, `propel
    /// setup`, restart).
    fn install(&self) -> Result<()>;
    /// Copies the daemon's API token to this host (user-only), for the TCP API.
    fn mirror_token(&self) -> Result<PathBuf>;
    /// `propel-engine setup` on this platform: the VM created and started, this build's daemon in
    /// it, its token mirrored. `shape` is the Lima VM's; WSL2 sizes its VM itself.
    fn setup(&self, shape: VmShape, force: bool, say: &mut dyn FnMut(&str)) -> Result<SetupReport>;
    /// [`VmStatus`] from what [`VmBridge::machine`] listed (the daemon's part is added by
    /// [`VmBridge::status`]).
    fn status_of(&self, m: Option<&Machine>) -> VmStatus;

    // ---- provided: the flows ----

    /// Holds the bridge's client-side lock (waited for): one command at a time starts the VM or
    /// replaces its daemon, and the others then see the result instead of starting or uploading
    /// again.
    fn lock(&self) -> Result<propel_core::fsx::FileLock> {
        propel_core::fsx::lock_file(&self.lock_path())
    }

    /// [`VmBridge::machine`], `None` too when [`VmBridge::tool_missing`]: what `uninstall` deletes
    /// (a second run on a host whose tool went is a success).
    fn machine_if_tool(&self) -> Result<Option<Machine>> {
        match self.machine() {
            Err(e) if self.tool_missing(&e) => Ok(None),
            r => r,
        }
    }

    /// The client every command uses: the endpoint, marked as bridged (no `direct` addresses:
    /// they are inside the VM).
    fn client(&self) -> Client {
        Client::with(self.endpoint(), None).bridged()
    }

    /// One `GET /v1/health`.
    fn health(&self) -> Result<Health> {
        self.client().with_timeout(self.timing().probe).get("/v1/health")
    }

    /// Whether `h` is this build's daemon.
    fn current(&self, h: &Health) -> bool {
        h.build_id == self.build_id() && h.api == propel_proto::API_VERSION
    }

    /// The payload's bytes; `env_unsupported` for a dev build without one: it has nothing to
    /// install.
    fn require_payload(&self) -> Result<&'static [u8]> {
        let p = self.payload();
        if p.present() {
            Ok(p.bytes)
        } else {
            Err(PropelError::EnvUnsupported {
                message: format!(
                    "this propel-engine is a dev build without the {} daemon the {} runs",
                    self.arch(),
                    self.kind()
                ),
                remedy: Some(format!("cargo xtask dist --target {}", self.dist_target())),
            })
        }
    }

    /// The progress line of an upgrade (see [`upgrading_in`]).
    fn upgrading(&self, from: Option<&str>, to: &str) -> String {
        upgrading_in(self.name(), from, to)
    }

    /// Asks systemd in the VM whether the daemon failed: [`failure_message_in`]. `None` when
    /// nothing failed, or the VM can't be asked.
    fn failed_daemon(&self) -> Option<String> {
        let out = self.diagnose()?;
        let (units, journal) = parse_diagnosis(&out);
        failure_message_in(self.name(), &units, &journal)
    }

    /// Health, polled until it answers or `ready` runs out.
    fn wait_healthy(&self) -> Result<Health> {
        self.wait(None)
    }

    /// [`VmBridge::wait_healthy`]; with `restart`, a VM that stops meanwhile (it was stopping
    /// when the command came) is started again, once. Every [`Timing::diagnose`] without an
    /// answer, systemd is asked whether the daemon failed: if it did (a crash loop that hit
    /// `start-limit-hit`), the wait ends at once with its last log lines.
    fn wait(&self, mut restart: Option<&mut dyn FnMut(&str)>) -> Result<Health> {
        let timing = self.timing();
        let t = Instant::now();
        let mut diagnose_at = timing.diagnose;
        let unreachable = |message: String| PropelError::DaemonUnreachable {
            host: self.host(),
            message,
        };
        loop {
            let e = match self.health() {
                Ok(h) => return Ok(h),
                Err(e) => e,
            };
            if restart.is_some() && self.machine()?.as_ref().is_some_and(|m| m.asleep) {
                if let Some(say) = restart.take() {
                    say(&self.starting());
                }
                self.start_vm()?;
                continue;
            }
            if t.elapsed() >= diagnose_at {
                if let Some(why) = self.failed_daemon() {
                    return Err(unreachable(format!(
                        "{why}\n  repair it with `propel-engine vm upgrade --force` (reinstalls and restarts the daemon), or look inside with `propel-engine vm shell`"
                    )));
                }
                diagnose_at = t.elapsed() + timing.diagnose;
            }
            if t.elapsed() >= timing.ready {
                return Err(unreachable(format!(
                    "no answer from the daemon in {} within {} s ({e}); look inside with `propel-engine vm shell` (`sudo systemctl status propel.socket propel.service`)",
                    self.name(),
                    timing.ready.as_secs()
                )));
            }
            std::thread::sleep(timing.poll);
        }
    }

    fn not_set_up(&self) -> PropelError {
        PropelError::DaemonUnreachable {
            host: self.host(),
            message: format!(
                "{} doesn't exist yet: run `propel-engine setup` (one-time, a few minutes)",
                self.name()
            ),
        }
    }

    /// The daemon, reachable and of this build: what every daemon command goes through. A
    /// current daemon costs one request; anything else is settled under [`VmBridge::lock`].
    fn ensure(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        if let Ok(h) = self.health()
            && self.current(&h)
        {
            return Ok(h);
        }
        self.settle(policy, say)
    }

    /// [`VmBridge::ensure`], except that a sleeping VM ([`Machine::asleep`]) is left asleep:
    /// `None` then, found with one listing (nothing started). For what only reads or ends
    /// instances: none can run in a stopped VM.
    fn ensure_awake(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Option<Health>> {
        match self.health() {
            Ok(h) if self.current(&h) => return Ok(Some(h)),
            Ok(_) => {}
            Err(_) if self.machine()?.as_ref().is_some_and(|m| m.asleep) => return Ok(None),
            Err(_) => {}
        }
        self.settle(policy, say).map(Some)
    }

    /// What `connect --no-start` reports, changing nothing: no lock, no start, no upgrade, no
    /// token mirrored, no session in the VM. The daemon's health when it answers (whatever its
    /// build); `None` when it doesn't (a sleeping VM, a daemon still starting);
    /// `daemon_unreachable` with no VM. A `401` stays `unauthorized`: the mirrored token is stale,
    /// and `connect` (which may change things) mirrors it again.
    fn probe(&self) -> Result<Option<Health>> {
        match self
            .client()
            .with_timeout(self.timing().probe)
            .get::<Health>("/v1/health")
        {
            Ok(h) => crate::connect::same_api(h).map(Some),
            Err(e) if e.code() == ErrorCode::Unauthorized => Err(PropelError::Unauthorized {
                message: format!(
                    "{e}; `propel-engine connect` (without --no-start) mirrors the daemon's token again"
                ),
            }),
            Err(_) => match self.machine()? {
                None => Err(self.not_set_up()),
                Some(_) => Ok(None),
            },
        }
    }

    /// The daemon reached and handshaken, under [`VmBridge::lock`].
    fn settle(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        let _lock = self.lock()?;
        let h = self.reach(say)?;
        self.handshake(h, policy, say)
    }

    /// The daemon's health, starting the VM when nothing answers (no handshake).
    fn reach(&self, say: &mut dyn FnMut(&str)) -> Result<Health> {
        match self.health() {
            Ok(h) => Ok(h),
            Err(_) => self.recover(say),
        }
    }

    /// Nothing answered: start a stopped VM, or wait for a running one.
    fn recover(&self, say: &mut dyn FnMut(&str)) -> Result<Health> {
        match self.machine()? {
            None => Err(self.not_set_up()),
            Some(m) if !m.running => {
                say(&self.starting());
                self.start_vm()?;
                self.wait_healthy()
            }
            Some(_) => {
                say(&format!("Waiting for the propel daemon in {}…", self.name()));
                self.wait(Some(say))
            }
        }
    }

    fn mismatch(&self, h: &Health, remedy: String) -> PropelError {
        PropelError::VersionMismatch {
            client: self.build_id().to_owned(),
            daemon: h.build_id.clone(),
            remedy: Some(remedy),
        }
    }

    /// The build-id handshake (step 3 above).
    fn handshake(&self, h: Health, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        match verdict(&h, self.current(&h), self.payload().present(), policy) {
            Verdict::Current => return Ok(h),
            Verdict::Replace => {
                say(&self.upgrading(Some(&h.build_id), self.build_id()));
                return self.upgrade(say);
            }
            Verdict::Drain => {
                say(&format!(
                    "warning: the daemon in {} is build {} (this propel-engine is {}); it is upgraded once it is idle",
                    self.name(),
                    h.build_id,
                    self.build_id()
                ));
                return Ok(h);
            }
            Verdict::Refuse => {}
        }
        Err(self.mismatch(
            &h,
            if h.is_busy() {
                format!(
                    "it is busy ({} instance(s), {} build(s), {} background job(s)): let them finish or `propel-engine kill --all`, or `propel-engine vm upgrade --force` (kills them)",
                    h.instances,
                    h.prepares_in_flight,
                    h.background_jobs()
                )
            } else {
                format!(
                    "this dev build can't upgrade it: `cargo xtask dist --target {}`{}",
                    self.dist_target(),
                    self.dev_daemon_hint()
                )
            },
        ))
    }

    /// The daemon now runs this build, or the payload is of another build.
    fn verify(&self, h: Health) -> Result<Health> {
        if h.build_id == self.build_id() {
            Ok(h)
        } else {
            Err(self.mismatch(
                &h,
                format!(
                    "the embedded {} propel-engine is of another build; rebuild with `cargo xtask dist --target {}`",
                    self.arch(),
                    self.dist_target()
                ),
            ))
        }
    }

    /// Installs this build's daemon and waits for it: the daemon's restart ends whatever it was
    /// running.
    fn upgrade(&self, say: &mut dyn FnMut(&str)) -> Result<Health> {
        self.install()?;
        let h = self.verify(self.wait_healthy()?)?;
        self.mirror_token()?;
        say(&format!(
            "✓ The daemon in {} runs build {}",
            self.name(),
            h.build_id
        ));
        Ok(h)
    }

    /// What `vm status` shows: no side effects (no start, no session in the VM).
    fn status(&self) -> Result<VmStatus> {
        let m = self.machine()?;
        let mut s = self.status_of(m.as_ref());
        if m.as_ref().is_some_and(|m| m.running) {
            match self.health() {
                Ok(h) => s.daemon = Some(self.daemon_info(h)),
                Err(e) => s.daemon_error = Some(e.to_string()),
            }
        }
        Ok(s)
    }

    /// The daemon's side of [`VmStatus`].
    fn daemon_info(&self, h: Health) -> DaemonInfo {
        DaemonInfo {
            current: h.build_id == self.build_id(),
            version: h.version,
            build_id: h.build_id,
            instances: h.instances,
            prepares_in_flight: h.prepares_in_flight,
            backend: None,
        }
    }
}

/// A [`VmStatus`] for `m` (`absent` when `None`), the shape in GiB, the paths left to fill.
pub fn base_status(name: &'static str, m: Option<&Machine>) -> VmStatus {
    VmStatus {
        name,
        status: m.map_or_else(|| "absent".to_owned(), |m| m.status.clone()),
        cpus: m.and_then(|m| m.cpus),
        memory_gib: gib(m.and_then(|m| m.memory)),
        disk_gib: gib(m.and_then(|m| m.disk)),
        lima_home: None,
        socket: None,
        distro_dir: None,
        api: None,
        daemon: None,
        daemon_error: None,
    }
}

/// Runs `c` with its output captured, killed after `limit` (a session into a stalled guest never
/// ends). `what` names it in errors (``limactl shell …``); `spawn_error` maps a failed spawn.
pub fn output_within(
    mut c: std::process::Command,
    limit: Duration,
    what: &str,
    spawn_error: impl FnOnce(&std::io::Error) -> PropelError,
) -> Result<std::process::Output> {
    use std::process::Stdio;
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(&e))?;
    // Drained meanwhile, so a chatty child never blocks on a full pipe.
    fn drain(r: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut v);
            }
            v
        })
    }
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            r => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PropelError::Internal(match r {
                    Err(e) => format!("waiting for {what}: {e}"),
                    _ => format!("{what} gave no answer within {} s", limit.as_secs_f32()),
                }));
            }
        }
    };
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// The elapsed time of a setup, for its report.
/// The exit code a shell reports for a child that ended with `st`: its own code, or 128 + the
/// signal that killed it (Unix).
pub fn exit_code(st: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&st) {
        return 128 + sig;
    }
    st.code().unwrap_or(1)
}

pub fn elapsed_ms(t0: Instant) -> u64 {
    u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
