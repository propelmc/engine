//! The Windows WSL2 bridge (spec §5.6): the daemon runs in a WSL2 distro of its own (`propel`,
//! imported from a pinned Ubuntu 24.04 rootfs into `%LOCALAPPDATA%\propel\wsl`), and the client
//! reaches its token-authenticated TCP listener (`127.0.0.1:7171` in the distro) on Windows' own
//! loopback, through WSL2's localhost forwarding.
//!
//! Every daemon command goes through [`WslBridge::ensure`]:
//!
//! 1. `GET /v1/health`;
//! 2. nothing answers: a stopped distro is started (one status line), a running one has its service
//!    started (and the distro again if it stops meanwhile), then health again — and from
//!    [`Timing::diagnose`] on, systemd is asked whether the daemon failed
//!    ([`guest::DIAGNOSE_SCRIPT`]), which ends the wait with its last journal lines;
//! 3. the build-id handshake ([`crate::handshake`]): an idle daemon of another build is upgraded in
//!    place (the embedded Linux `propel-engine` is installed and the service restarted).
//!
//! Steps 2–3 run under [`WslBridge::lock`], so concurrent commands start the distro or upgrade its
//! daemon once. What only reads instances (`ls`, `kill`, `ping`) never wakes a sleeping distro
//! ([`WslBridge::ensure_awake`]), and `connect --no-start` changes nothing at all
//! ([`WslBridge::probe`]).
//!
//! - **The distro lives while something holds it:** WSL stops a distro with no `wsl.exe`
//!   session left, systemd services or not. Starting it spawns a detached holder session
//!   ([`guest::HOLD_SCRIPT`]) that starts `propel.service` and lasts as long as it runs: the daemon's
//!   `--idle-exit` (the [`guest::IDLE_DROPIN`]) ends the service, the holder with it, and WSL then
//!   stops the idle distro, handing its memory back to Windows.
//! - **The token** is read from the distro (`/var/lib/propel/api-token`) and mirrored to
//!   `%LOCALAPPDATA%\propel\api-token` (a per-user directory); a daemon that answers `401` (a
//!   distro set up again) has it mirrored again, once.
//! - **Its CPUs and memory** are WSL2's own: `%UserProfile%\.wslconfig`, then `wsl --shutdown`.
//!
//! Every command in the distro runs as root without a shell on the Windows side (`wsl.exe -d
//! propel -u root --cd / --exec sh -c SCRIPT`).
//!
//! All of it is plain logic over the [`Wslctl`] trait and the daemon's TCP API, so it runs (and is
//! tested) on Linux, macOS and Windows alike; only [`crate::ctx::Ctx::from_env`] decides that a
//! Windows build uses it.

pub(crate) mod exe;
pub(crate) mod guest;

use crate::client::{Client, Target};
use crate::handshake::{Policy, Verdict, verdict};
use exe::{RealWslctl, Wslctl};
use guest::IdleTimeout;
use propel_core::assets::download::{Expected, Http, Transport, UreqTransport, fetch_verified, is_verified};
use propel_core::daemon::listen::TOKEN_FILE;
use propel_core::digest::Sha256Hex;
use propel_core::windows::{WslDistro, parse_list_quiet, parse_list_verbose, wsl_version};
use propel_core::{PropelError, Result};
use propel_proto::ErrorCode;
use propel_proto::api::Health;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The WSL distro.
pub const DISTRO: &str = "propel";
/// `wsl.exe`'s arguments for anything in the distro: as root, in its `/` (never the Windows
/// directory translated to a `/mnt/c/…` drvfs mount).
const AS_ROOT: [&str; 6] = ["-d", DISTRO, "-u", "root", "--cd", "/"];
/// The distro's disk (`ext4.vhdx`), under `%LOCALAPPDATA%\propel`.
pub const DISTRO_DIR: &str = "wsl";
/// The distro's disk in [`DISTRO_DIR`], which `wsl --import` creates.
pub const DISK: &str = "ext4.vhdx";
/// Downloads kept between setups, under `%LOCALAPPDATA%\propel`.
pub const CACHE_DIR: &str = "cache";
/// The client-side lock that serialises starting the distro, upgrading its daemon and `setup`
/// between concurrent `propel-engine` commands, under `%LOCALAPPDATA%\propel`.
pub const BRIDGE_LOCK: &str = ".propel-bridge.lock";

/// Where Windows reaches the daemon: WSL2 forwards the distro's loopback listener
/// (`propel-engine serve --http 127.0.0.1:7171`) to its own loopback.
const API: &str = crate::cli::DEFAULT_HTTP;

/// The distro's root filesystem: Canonical's Ubuntu 24.04 LTS WSL image, pinned (spec §5.6).
/// It ships systemd, `debugfs`, `mke2fs` and `curl`, and an `/etc/wsl.conf` that boots systemd.
pub const ROOTFS_URL: &str = "https://cloud-images.ubuntu.com/wsl/releases/24.04/20240423/ubuntu-noble-wsl-amd64-24.04lts.rootfs.tar.gz";
/// [`ROOTFS_URL`]'s sha256, as its release's `SHA256SUMS` lists it.
pub const ROOTFS_SHA256: &str = "2a790896740b14d637dbdc583cce1ba081ac53b9e9cdb46dc09a2f73abbd9934";
/// [`ROOTFS_URL`]'s exact size: a download stops one byte past it.
pub const ROOTFS_SIZE: u64 = 356_736_729;
/// The cached rootfs, under [`CACHE_DIR`].
pub const ROOTFS_FILE: &str = "ubuntu-noble-wsl-amd64-24.04lts.rootfs.tar.gz";

/// The rootfs a setup imports: [`RootfsPin::pinned`], unless a test serves a small one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootfsPin {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

impl RootfsPin {
    pub fn pinned() -> RootfsPin {
        RootfsPin {
            url: ROOTFS_URL.into(),
            sha256: ROOTFS_SHA256.into(),
            size: ROOTFS_SIZE,
        }
    }
}

/// What to suggest when the daemon runs out of memory for another instance: WSL2 sizes its VM
/// from `.wslconfig`.
pub const WSL_MEMORY_HINT: &str =
    "set memory=12GB under [wsl2] in %UserProfile%\\.wslconfig, then `wsl --shutdown`";

/// How `wsl --install` is suggested when WSL 2 is missing.
pub const INSTALL_WSL: &str =
    "`wsl --install --no-distribution` (as administrator), reboot, then `propel-engine setup`";

/// The phase shown while a stopped distro starts.
const STARTING: &str = "Starting the propel distro (WSL2, a few seconds)…";

/// The `cargo xtask dist --target` that embeds the daemon in this client.
pub const DIST_TARGET: &str = "x86_64-pc-windows-msvc";

/// How long the bridge waits for things.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Between health polls.
    pub poll: Duration,
    /// One health request.
    pub probe: Duration,
    /// For the daemon to answer once the distro starts.
    pub ready: Duration,
    /// How long health may go unanswered before systemd is asked whether the daemon failed
    /// ([`WslBridge::failed_daemon`], one session in the distro), and how often again after that: a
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

/// The Linux `propel-engine` this client installs into the distro.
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
    /// The one built in (`PROPEL_LINUX_X86_64`), or the stub.
    pub fn embedded() -> Payload {
        Payload {
            bytes: embedded::LINUX_X86_64,
            sha256: embedded::LINUX_X86_64_SHA256,
        }
    }

    pub fn present(&self) -> bool {
        !self.bytes.is_empty()
    }
}

/// The distro as WSL lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Distro {
    /// Its state, lower case (`running`, `stopped`, `installing`, …).
    pub state: String,
    pub running: bool,
    /// Stopped (by its idle timeout, `propel-engine vm stop` or a reboot of the PC): nothing runs
    /// in it, so nothing can be listed or killed there.
    pub asleep: bool,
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
    /// What runs instances (`firecracker`: KVM works in the distro; `gvisor`: no KVM): nested
    /// virtualization is the user's switch.
    pub backend: String,
}

/// `propel-engine vm status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VmStatus {
    pub name: &'static str,
    /// `absent` (not set up), else [`Distro::state`].
    pub status: String,
    /// Where the distro's disk lives.
    pub distro_dir: PathBuf,
    /// The API over WSL's localhost forwarding.
    pub api: String,
    /// The daemon, when the distro runs and it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon: Option<DaemonInfo>,
    /// Why a running distro's daemon didn't answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_error: Option<String>,
}

/// `propel-engine setup` on Windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupReport {
    pub schema: &'static str,
    pub platform: &'static str,
    /// The distro was created by this run.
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

/// The states `wsl --list --verbose` prints on an English Windows.
const KNOWN_STATES: [&str; 5] = ["running", "stopped", "installing", "converting", "uninstalling"];

/// `state` is one of [`KNOWN_STATES`] (any case): not localized.
fn known_state(state: &str) -> bool {
    KNOWN_STATES.contains(&state.to_lowercase().as_str())
}

/// `d`, a line of `wsl --list --verbose`, as [`Distro`]. `running` is the list's say when it is in
/// English; a localized state is decided by `running_names` (`wsl --list --running --quiet`, which is
/// never localized), and is then `running` or `stopped` (what `vm status` and the doctor decide on),
/// never the localized word.
fn listed(d: &WslDistro, running_names: Option<&[String]>) -> Distro {
    let running = if known_state(&d.state) {
        d.running()
    } else {
        running_names.is_some_and(|n| n.iter().any(|n| n == &d.name))
    };
    let state = if known_state(&d.state) {
        d.state.to_lowercase()
    } else if running {
        "running".to_owned()
    } else {
        "stopped".to_owned()
    };
    let busy = matches!(state.as_str(), "installing" | "converting" | "uninstalling");
    Distro {
        state,
        running,
        asleep: !running && !busy,
    }
}

/// Removes directory `dir` if it is empty: whether it did. Absent or not empty is no error.
fn remove_empty_dir(dir: &Path) -> Result<bool> {
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(true),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(PropelError::io("remove", dir, e)),
    }
}

/// The bridge: where the distro lives and how to reach it.
#[derive(Clone)]
pub struct WslBridge {
    /// `%LOCALAPPDATA%\propel`.
    pub home: PathBuf,
    /// The distro's disk: `%LOCALAPPDATA%\propel\wsl`.
    pub distro_dir: PathBuf,
    /// Where the API is reached: [`API`].
    pub api: String,
    pub wslctl: Arc<dyn Wslctl>,
    /// Fetches the rootfs.
    pub transport: Arc<dyn Transport>,
    pub rootfs: RootfsPin,
    pub payload: Payload,
    /// This client's build id (what the daemon must report).
    pub build_id: String,
    pub timing: Timing,
}

impl std::fmt::Debug for WslBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WslBridge")
            .field("distro_dir", &self.distro_dir)
            .field("api", &self.api)
            .field("payload", &self.payload.sha256)
            .field("build_id", &self.build_id)
            .finish_non_exhaustive()
    }
}

impl WslBridge {
    /// The bridge under `home` (`%LOCALAPPDATA%\propel`), with the real `wsl.exe` and payload.
    pub fn real(home: &Path, build_id: &str) -> WslBridge {
        WslBridge::new(
            home,
            Arc::new(RealWslctl::default()),
            Arc::new(UreqTransport::default()),
            Payload::embedded(),
            build_id,
        )
    }

    pub fn new(
        home: &Path,
        wslctl: Arc<dyn Wslctl>,
        transport: Arc<dyn Transport>,
        payload: Payload,
        build_id: &str,
    ) -> WslBridge {
        WslBridge {
            home: home.to_path_buf(),
            distro_dir: home.join(DISTRO_DIR),
            api: API.to_owned(),
            wslctl,
            transport,
            rootfs: RootfsPin::pinned(),
            payload,
            build_id: build_id.to_owned(),
            timing: Timing::default(),
        }
    }

    // ---- where things are ----

    /// The daemon's token-authenticated TCP API: what `propel-engine connect` hands to clients.
    pub fn url(&self) -> String {
        format!("http://{}", self.api)
    }

    /// Where [`WslBridge::mirror_token`] puts the daemon's API token.
    pub fn token_path(&self) -> PathBuf {
        self.home.join(TOKEN_FILE)
    }

    pub fn lock_path(&self) -> PathBuf {
        self.home.join(BRIDGE_LOCK)
    }

    /// Holds the bridge's client-side lock (waited for): one command at a time starts the distro or
    /// replaces its daemon, and the others then see the result instead of starting or uploading
    /// again.
    pub fn lock(&self) -> Result<propel_core::fsx::FileLock> {
        propel_core::fsx::lock_file(&self.lock_path())
    }

    /// The client every command uses, marked as bridged (no `direct` addresses: they are inside the
    /// distro).
    pub fn client(&self) -> Client {
        let token = std::fs::read_to_string(self.token_path())
            .ok()
            .and_then(|t| crate::ctx::clean_token(&t));
        let addr = self.api.clone();
        Client::with(Target::Tcp { addr, token }, None).bridged()
    }

    // ---- WSL and the distro ----

    /// The distro's line in `wsl --list --verbose`, if it exists. A failing list is
    /// none (`wsl --list` fails when no distro exists), except when `wsl.exe` itself is missing
    /// or the distro's disk is there: then WSL itself failed (its service, a transient error),
    /// and that is the error, never "not set up" (which `setup` would answer with an import).
    fn list(&self) -> Result<Option<WslDistro>> {
        let text = match self.wslctl.run(&["--list", "--verbose"], None) {
            Ok(t) => t,
            Err(e @ PropelError::EnvUnsupported { .. }) => return Err(e),
            Err(e) if self.distro_dir.join(DISK).exists() => return Err(e),
            Err(_) => return Ok(None),
        };
        Ok(parse_list_verbose(&text).into_iter().find(|d| d.name == DISTRO))
    }

    /// The distro, if it exists (nothing is started). A WSL 1 distro can't run the daemon (no
    /// systemd, no KVM).
    pub fn distro(&self) -> Result<Option<Distro>> {
        let Some(d) = self.list()? else {
            return Ok(None);
        };
        if d.version != 2 {
            return Err(PropelError::EnvUnsupported {
                message: format!(
                    "the {DISTRO} distro runs on WSL {}, and the daemon needs WSL 2",
                    d.version
                ),
                remedy: Some(format!(
                    "`wsl --set-version {DISTRO} 2`, then `propel-engine setup`"
                )),
            });
        }
        let names = if known_state(&d.state) {
            None
        } else {
            Some(parse_list_quiet(
                &self
                    .wslctl
                    .run(&["--list", "--running", "--quiet"], None)
                    .unwrap_or_default(),
            ))
        };
        Ok(Some(listed(&d, names.as_deref())))
    }

    /// [`WslBridge::distro`], `None` too when WSL isn't installed: what `uninstall` deletes (a second
    /// run on a PC whose WSL went is a success).
    pub fn distro_if_wsl(&self) -> Result<Option<Distro>> {
        match self.distro() {
            Err(e) if exe::is_not_installed(&e) => Ok(None),
            r => r,
        }
    }

    /// `wsl.exe -d propel -u root --cd / --exec sh -c SCRIPT`: no shell on the Windows side.
    fn root(script: &str) -> Vec<&str> {
        let mut args = AS_ROOT.to_vec();
        args.extend(["--exec", "sh", "-c", script]);
        args
    }

    /// `script` in the distro as root (starting it if it is stopped).
    fn run_root(&self, script: &str, input: Option<&[u8]>) -> Result<String> {
        self.wslctl.run(&Self::root(script), input)
    }

    /// Spawns the holder ([`guest::HOLD_SCRIPT`]), which starts the distro and the daemon in it.
    pub fn start_distro(&self) -> Result<()> {
        self.wslctl.spawn(&Self::root(guest::HOLD_SCRIPT))
    }

    /// Stops the running distro (its instances end with it).
    pub fn stop_distro(&self) -> Result<()> {
        self.wslctl.run(&["--terminate", DISTRO], None).map(drop)
    }

    /// `wsl --unregister propel` (the distro and its disk), then its directory, which
    /// `--unregister` leaves behind, empty. Only if empty: under a `PROPEL_HOME` of the user's
    /// choosing it may be a directory of theirs (other distros' disks), never removed with
    /// what's in it.
    fn unregister(&self) -> Result<()> {
        self.wslctl.run(&["--unregister", DISTRO], None)?;
        remove_empty_dir(&self.distro_dir).map(drop)
    }

    /// Deletes the distro if it `exists`, with everything in it, then the mirrored token: whether that
    /// was there. The rootfs download stays cached: `propel-engine setup` imports it again.
    pub fn delete(&self, exists: bool, say: &mut dyn FnMut(&str)) -> Result<bool> {
        if exists {
            say(&format!("Deleting {DISTRO}…"));
            self.unregister()?;
        }
        propel_core::fsx::remove_existing(&self.token_path())
    }

    /// Removes what is left once the distro is deleted (`uninstall --purge`): the rootfs download (and
    /// a crashed download's temp files), then the cache directory and the distro's directory if that
    /// left them empty. Never a directory with what else is in it: under a `PROPEL_HOME` of the user's
    /// choosing they may hold the user's files. What it removed.
    pub fn purge(&self) -> Result<Vec<PathBuf>> {
        let cache = self.home.join(CACHE_DIR);
        let mut removed = Vec::new();
        let mut files = vec![ROOTFS_FILE.to_owned()];
        if let Ok(rd) = std::fs::read_dir(&cache) {
            let prefix = format!(".{ROOTFS_FILE}.");
            files.extend(
                rd.filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .filter(|n| n.starts_with(&prefix) && propel_core::fsx::is_temp_sibling(n)),
            );
        }
        files.sort();
        for f in files {
            let p = cache.join(f);
            if propel_core::fsx::remove_existing(&p)? {
                removed.push(p);
            }
        }
        for dir in [cache, self.distro_dir.clone()] {
            if remove_empty_dir(&dir)? {
                removed.push(dir);
            }
        }
        Ok(removed)
    }

    /// A shell (or `command`) in the running distro, on this terminal.
    pub fn shell(&self, command: &[String]) -> Result<()> {
        let mut args = AS_ROOT.to_vec();
        if !command.is_empty() {
            args.push("--exec");
            args.extend(command.iter().map(String::as_str));
        }
        crate::exit_with(self.wslctl.attach(&args)?);
        Ok(())
    }

    // ---- the daemon ----

    /// One `GET /v1/health`; a `401` (the distro was set up again, with a new token) mirrors
    /// the token again and asks once more.
    pub fn health(&self) -> Result<Health> {
        match self.ask() {
            Err(e) if e.code() == ErrorCode::Unauthorized => {
                self.mirror_token()?;
                self.ask()
            }
            r => r,
        }
    }

    fn ask(&self) -> Result<Health> {
        self.client().with_timeout(self.timing.probe).get("/v1/health")
    }

    /// Whether `h` is this build's daemon.
    pub fn current(&self, h: &Health) -> bool {
        h.build_id == self.build_id && h.api == propel_proto::API_VERSION
    }

    /// The daemon, reachable and of this build: what every daemon command goes through. A
    /// current daemon costs one request; anything else is settled under [`WslBridge::lock`].
    pub fn ensure(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        if let Ok(h) = self.health()
            && self.current(&h)
        {
            return Ok(h);
        }
        self.settle(policy, say)
    }

    /// [`WslBridge::ensure`], except that a sleeping distro ([`Distro::asleep`]) is left asleep:
    /// `None` then, found with one listing (nothing started). For what only reads or ends
    /// instances: none can run in a stopped distro.
    pub fn ensure_awake(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Option<Health>> {
        match self.health() {
            Ok(h) if self.current(&h) => return Ok(Some(h)),
            Ok(_) => {}
            Err(_) if self.distro()?.as_ref().is_some_and(|d| d.asleep) => return Ok(None),
            Err(_) => {}
        }
        self.settle(policy, say).map(Some)
    }

    /// What `connect --no-start` reports, changing nothing: no lock, no start, no upgrade, no
    /// token mirrored, no session in the distro. The daemon's health when it answers (whatever its
    /// build); `None` when it doesn't (a sleeping distro, a daemon still starting);
    /// `daemon_unreachable` with no distro. A `401` stays `unauthorized`: the mirrored token is stale,
    /// and `connect` (which may change things) mirrors it again.
    pub fn probe(&self) -> Result<Option<Health>> {
        match self.ask() {
            Ok(h) => crate::connect::same_api(h).map(Some),
            Err(e) if e.code() == ErrorCode::Unauthorized => Err(PropelError::Unauthorized {
                message: format!(
                    "{e}; `propel-engine connect` (without --no-start) mirrors the daemon's token again"
                ),
            }),
            Err(_) => match self.distro()? {
                None => Err(self.not_set_up()),
                Some(_) => Ok(None),
            },
        }
    }

    /// The daemon reached and handshaken, under [`WslBridge::lock`].
    fn settle(&self, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        let _lock = self.lock()?;
        let h = self.reach(say)?;
        self.handshake(h, policy, say)
    }

    /// The daemon's health, started when nothing answers (no handshake): it isn't socket-activated
    /// here, so a running distro has its service started too.
    pub fn reach(&self, say: &mut dyn FnMut(&str)) -> Result<Health> {
        if let Ok(h) = self.health() {
            return Ok(h);
        }
        match self.distro()? {
            None => Err(self.not_set_up()),
            Some(d) if !d.running => {
                say(STARTING);
                self.start_distro()?;
                self.wait_healthy()
            }
            Some(_) => {
                say(&format!("Starting the propel daemon in {DISTRO}…"));
                self.start_distro()?;
                self.wait(Some(say))
            }
        }
    }

    fn unreachable(&self, message: String) -> PropelError {
        PropelError::DaemonUnreachable {
            host: self.url(),
            message,
        }
    }

    fn not_set_up(&self) -> PropelError {
        self.unreachable(format!(
            "{DISTRO} doesn't exist yet: run `propel-engine setup` (one-time, a few minutes)"
        ))
    }

    /// Asks systemd in the distro whether the daemon failed: [`guest::failure_message`]. `None` when
    /// nothing failed, or the distro can't be asked.
    fn failed_daemon(&self) -> Option<String> {
        let out = self
            .wslctl
            .run_within(&Self::root(guest::DIAGNOSE_SCRIPT), guest::DIAGNOSE_LIMIT)
            .ok()?;
        let (units, journal) = guest::parse_diagnosis(&out);
        guest::failure_message(&units, &journal)
    }

    /// Health, polled until it answers or `ready` runs out.
    fn wait_healthy(&self) -> Result<Health> {
        self.wait(None)
    }

    /// [`WslBridge::wait_healthy`]; with `restart`, a distro that stops meanwhile (it was stopping
    /// when the command came) is started again, once. Every [`Timing::diagnose`] without an
    /// answer, systemd is asked whether the daemon failed: if it did (a crash loop that hit
    /// `start-limit-hit`), the wait ends at once with its last log lines.
    fn wait(&self, mut restart: Option<&mut dyn FnMut(&str)>) -> Result<Health> {
        let timing = self.timing;
        let t = Instant::now();
        let mut diagnose_at = timing.diagnose;
        loop {
            let e = match self.health() {
                Ok(h) => return Ok(h),
                Err(e) => e,
            };
            if restart.is_some() && self.distro()?.as_ref().is_some_and(|d| d.asleep) {
                if let Some(say) = restart.take() {
                    say(STARTING);
                }
                self.start_distro()?;
                continue;
            }
            if t.elapsed() >= diagnose_at {
                if let Some(why) = self.failed_daemon() {
                    return Err(self.unreachable(format!(
                        "{why}\n  repair it with `propel-engine vm upgrade --force` (reinstalls and restarts the daemon), or look inside with `propel-engine vm shell`"
                    )));
                }
                diagnose_at = t.elapsed() + timing.diagnose;
            }
            if t.elapsed() >= timing.ready {
                return Err(self.unreachable(format!(
                    "no answer from the daemon in {DISTRO} within {} s ({e}); look inside with `propel-engine vm shell` (`systemctl status propel.service`)",
                    timing.ready.as_secs()
                )));
            }
            std::thread::sleep(timing.poll);
        }
    }

    fn mismatch(&self, h: &Health, remedy: String) -> PropelError {
        PropelError::VersionMismatch {
            client: self.build_id.clone(),
            daemon: h.build_id.clone(),
            remedy: Some(remedy),
        }
    }

    /// The build-id handshake (step 3 above).
    pub fn handshake(&self, h: Health, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Health> {
        match verdict(&h, self.current(&h), self.payload.present(), policy) {
            Verdict::Current => return Ok(h),
            Verdict::Replace => return self.upgrade(Some(&h.build_id), say),
            Verdict::Drain => {
                say(&format!(
                    "warning: the daemon in {DISTRO} is build {} (this propel-engine is {}); it is upgraded once it is idle",
                    h.build_id, self.build_id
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
                format!("this dev build can't upgrade it: `cargo xtask dist --target {DIST_TARGET}`")
            },
        ))
    }

    /// The daemon now runs this build, or the payload is of another build.
    fn verify(&self, h: Health) -> Result<Health> {
        if h.build_id == self.build_id {
            Ok(h)
        } else {
            Err(self.mismatch(
                &h,
                format!(
                    "the embedded Linux propel-engine is of another build; rebuild with `cargo xtask dist --target {DIST_TARGET}`"
                ),
            ))
        }
    }

    /// Installs this build's daemon in place of one of build `from` (`None`: it doesn't answer) and
    /// waits for it: the daemon's restart ends whatever it was running.
    pub fn upgrade(&self, from: Option<&str>, say: &mut dyn FnMut(&str)) -> Result<Health> {
        let to = &self.build_id;
        say(&match from {
            Some(from) => format!("Upgrading the propel daemon in {DISTRO} (build {from} → {to})…"),
            None => format!("Reinstalling the propel daemon in {DISTRO} (build {to})…"),
        });
        self.install()?;
        let h = self.verify(self.wait_healthy()?)?;
        self.mirror_token()?;
        say(&format!("✓ The daemon in {DISTRO} runs build {}", h.build_id));
        Ok(h)
    }

    /// The payload's bytes; `env_unsupported` for a dev build without one: it has nothing to
    /// install.
    pub fn require_payload(&self) -> Result<&'static [u8]> {
        if self.payload.present() {
            Ok(self.payload.bytes)
        } else {
            Err(PropelError::EnvUnsupported {
                message:
                    "this propel-engine is a dev build without the linux-x86_64 daemon the WSL distro runs"
                        .into(),
                remedy: Some(format!("cargo xtask dist --target {DIST_TARGET}")),
            })
        }
    }

    /// Pipes the payload into the distro ([`guest::stage_script`]), runs [`guest::INSTALL_SCRIPT`], and
    /// holds the distro for the restarted daemon: three sessions, no file on Windows.
    fn install(&self) -> Result<()> {
        let bytes = self.require_payload()?;
        let sha = self.payload.sha256.unwrap_or_default();
        self.run_root(&guest::stage_script(sha), Some(bytes))?;
        self.run_root(guest::INSTALL_SCRIPT, None)?;
        self.start_distro()
    }

    /// Copies the daemon's API token to `%LOCALAPPDATA%\propel\api-token` (a per-user
    /// directory; `0600` where modes exist).
    pub fn mirror_token(&self) -> Result<PathBuf> {
        let t = self.run_root(&format!("cat {}", guest::TOKEN), None)?;
        let t = t.trim();
        if t.is_empty() {
            return Err(PropelError::Internal(format!(
                "{DISTRO}:{} is empty",
                guest::TOKEN
            )));
        }
        let p = self.token_path();
        propel_core::fsx::write_atomic(&p, format!("{t}\n").as_bytes(), 0o600)?;
        Ok(p)
    }

    /// Sets the daemon's idle timeout ([`guest::idle_script`]) and restarts it on it, then spawns a
    /// holder: the old one keeps holding through the restart if it sees the daemon back, else
    /// the new one takes over ([`guest::HOLD_SCRIPT`]).
    pub fn set_idle_timeout(&self, t: IdleTimeout) -> Result<()> {
        self.run_root(&guest::idle_script(t), None)?;
        self.start_distro()
    }

    /// What `vm status` shows: no side effects (no start, no session in the distro).
    pub fn status(&self) -> Result<VmStatus> {
        let d = self.distro()?;
        let running = d.as_ref().is_some_and(|d| d.running);
        let mut s = VmStatus {
            name: DISTRO,
            status: d.map_or_else(|| "absent".to_owned(), |d| d.state),
            distro_dir: self.distro_dir.clone(),
            api: self.url(),
            daemon: None,
            daemon_error: None,
        };
        if running {
            match self.health() {
                Ok(h) => {
                    s.daemon = Some(DaemonInfo {
                        current: h.build_id == self.build_id,
                        backend: h.backend.as_str().to_owned(),
                        version: h.version,
                        build_id: h.build_id,
                        instances: h.instances,
                        prepares_in_flight: h.prepares_in_flight,
                    });
                }
                Err(e) => s.daemon_error = Some(e.to_string()),
            }
        }
        Ok(s)
    }

    // ---- setup ----

    /// WSL 2 is installed: `wsl --version` answers (the inbox WSL 1 of an old Windows 10
    /// doesn't know it), at 2.0 or later.
    fn check_wsl(&self) -> Result<()> {
        let out = self.wslctl.run(&["--version"], None).map_err(|e| match e {
            e @ PropelError::EnvUnsupported { .. } => e,
            e => PropelError::EnvUnsupported {
                message: format!(
                    "WSL 2 isn't installed (or this is the old inbox WSL without `wsl --version`): {e}"
                ),
                remedy: Some(INSTALL_WSL.into()),
            },
        })?;
        let line = out
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        match wsl_version(line) {
            Some(v) if v >= propel_core::windows::MIN_WSL => Ok(()),
            _ => Err(PropelError::EnvUnsupported {
                message: format!("WSL {line:?} is too old: propel-engine needs WSL 2.0 or later"),
                remedy: Some("`wsl --update`, then `propel-engine setup`".into()),
            }),
        }
    }

    /// The pinned rootfs in the cache (downloaded and verified unless it already is).
    fn rootfs(&self, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
        let pin = &self.rootfs;
        let want: Sha256Hex = pin
            .sha256
            .parse()
            .map_err(|e| PropelError::Internal(format!("the rootfs pin: {e}")))?;
        let p = self.home.join(CACHE_DIR).join(ROOTFS_FILE);
        if !is_verified(&p, &want)? {
            say(&format!(
                "Downloading Ubuntu 24.04 for the {DISTRO} distro ({} MiB, once)…",
                pin.size >> 20
            ));
            let expected = Expected {
                sha256: want,
                size: Some(pin.size),
                mode: 0o644,
            };
            fetch_verified(&Http::new(self.transport.clone()), &pin.url, &[], &expected, &p)?;
        }
        Ok(p)
    }

    /// The distro's `/etc/wsl.conf` set to [`guest::WSL_CONF`]; `true` when it changed (the distro
    /// must restart to read it).
    fn configure(&self) -> Result<bool> {
        Ok(self
            .run_root(&guest::wsl_conf_script(), None)?
            .contains("changed"))
    }

    /// Imports the pinned rootfs as the `propel` distro (WSL 2).
    fn import(&self, say: &mut dyn FnMut(&str)) -> Result<Distro> {
        fn arg(p: &Path) -> Result<&str> {
            p.to_str()
                .ok_or_else(|| PropelError::InvalidArgument(format!("{}: not a UTF-8 path", p.display())))
        }
        let rootfs = self.rootfs(say)?;
        say(&format!("Creating the {DISTRO} distro (WSL 2, Ubuntu 24.04)…"));
        std::fs::create_dir_all(&self.distro_dir)
            .map_err(|e| PropelError::io("create", &self.distro_dir, e))?;
        let (dir, rootfs) = (arg(&self.distro_dir)?, arg(&rootfs)?);
        self.wslctl
            .run(&["--import", DISTRO, dir, rootfs, "--version", "2"], None)?;
        self.distro()?.ok_or_else(|| {
            PropelError::Internal(format!("`wsl --import` succeeded but {DISTRO} isn't listed"))
        })
    }

    /// `propel-engine setup` on Windows (spec §5.6): WSL 2 checked, the distro imported unless it
    /// exists, its `wsl.conf` set (systemd), this build's daemon installed (`propel-engine setup`
    /// inside picks Firecracker where the distro has KVM, else gVisor), its token mirrored. A second
    /// run with everything in place changes nothing (two `wsl.exe` calls, one health request).
    pub fn setup(&self, force: bool, say: &mut dyn FnMut(&str)) -> Result<SetupReport> {
        let t0 = Instant::now();
        self.require_payload()?;
        self.check_wsl()?;
        let _lock = self.lock()?;
        let (d, created) = match self.distro()? {
            Some(d) => (d, false),
            None => (self.import(say)?, true),
        };
        let mut running = d.running;
        if self.configure()? {
            // WSL reads wsl.conf at the distro's start: the next session boots systemd.
            self.stop_distro()?;
            running = false;
        }
        // Stopped before this run (or for wsl.conf): this run starts it (the install does, for
        // a new distro).
        let started = !running;
        if started && !created {
            say(STARTING);
            self.start_distro()?;
        }
        let token = self.token_path();
        // A mirrored token means a daemon was installed: one the distro just started gets time
        // to answer.
        let current = !force
            && !created
            && token.is_file()
            && if started {
                self.wait_healthy()
            } else {
                self.health()
            }
            .is_ok_and(|h| self.current(&h));
        if !current {
            say(&format!(
                "Installing propel-engine {} and its runtime in {DISTRO} (the first time downloads ~300 MiB)…",
                self.build_id
            ));
            self.install()?;
            let h = self.wait_healthy()?;
            self.verify(h)?;
            self.mirror_token()?;
        }
        Ok(SetupReport {
            schema: "propel.setup/v1",
            platform: "windows",
            created,
            started,
            installed: !current,
            build_id: self.build_id.clone(),
            token,
            vm: self.status()?,
            elapsed_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

#[cfg(test)]
mod tests;
