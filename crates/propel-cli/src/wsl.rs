//! The Windows WSL2 bridge (spec §5.6): the daemon runs in a WSL2 distro of its own (`propel`,
//! imported from a pinned Ubuntu 24.04 rootfs into `%LOCALAPPDATA%\propel\wsl`), and the client
//! reaches its token-authenticated TCP listener (`127.0.0.1:7171` in the distro) on Windows' own
//! loopback, through WSL2's localhost forwarding.
//!
//! Everything here is plain logic over the [`Wslctl`] trait and the daemon's TCP API, so it runs
//! (and is tested) on Linux, macOS and Windows alike; only [`crate::ctx::Ctx::from_env`] decides
//! that a Windows build uses it. The flows ([`VmBridge::ensure`]: health, start, handshake,
//! upgrade) are the Lima bridge's ([`crate::bridge`]); what differs is the VM:
//!
//! - **No socket activation:** the API is the service's own TCP listener, so a running distro
//!   whose daemon isn't up has its service started ([`WslBridge`]'s `recover`).
//! - **The distro lives while something holds it:** WSL stops a distro with no `wsl.exe`
//!   session left, systemd services or not. Starting it spawns a detached holder session
//!   ([`HOLD_SCRIPT`]) that starts `propel.service` and lasts as long as it runs: the daemon's
//!   `--idle-exit` (the [`IDLE_DROPIN`], without macOS' `--idle-poweroff`) ends the service,
//!   the holder with it, and WSL then stops the idle distro, handing its memory back to Windows.
//! - **The token** is read from the distro (`/var/lib/propel/api-token`) and mirrored to
//!   `%LOCALAPPDATA%\propel\api-token` (a per-user directory); a daemon that answers `401` (a
//!   distro set up again) has it mirrored again, once.
//! - **Its shape** (CPUs, memory) is WSL2's own: `%UserProfile%\.wslconfig`, then
//!   `wsl --shutdown`. `propel-engine vm config --cpus/--memory/--disk` is refused here.
//!
//! Every command in the distro runs as root without a shell on the Windows side (`wsl.exe -d
//! propel -u root --cd / --exec sh -c SCRIPT`), with `WSL_UTF8=1` so `wsl.exe`'s own messages
//! are UTF-8 (older WSLs ignore it and write UTF-16LE: [`propel_core::windows::decode_output`]
//! takes either). `wsl.exe` itself runs in `fixed_cwd` (`%SystemRoot%`, else the temp
//! directory), never the caller's: the detached holder would keep that one from being removed for
//! as long as it lives.

use crate::bridge::{
    DIAGNOSE_LIMIT, DIAGNOSE_SCRIPT, DaemonInfo, GUEST_STAGING, GUEST_TOKEN, IdleTimeout, Machine, Payload,
    SetupReport, Timing, VmBridge, VmStatus, boot_idle, idle_dropin_with, tail_of, write_dropin,
};
use crate::client::Target;
use propel_core::assets::download::{Expected, Http, Transport, UreqTransport, fetch_verified, is_verified};
use propel_core::daemon::listen::TOKEN_FILE;
use propel_core::digest::Sha256Hex;
use propel_core::macos::VmShape;
use propel_core::windows::{WslDistro, decode_output, parse_list_quiet, parse_list_verbose, wsl_version};
use propel_core::{PropelError, Result};
use propel_proto::api::Health;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

/// The distro's `/etc/wsl.conf`: systemd as PID 1 (the daemon is a systemd service), and no
/// Windows `PATH` in Linux processes (the daemon runs Linux tools only).
pub const WSL_CONF: &str = "[boot]\nsystemd=true\n\n[interop]\nappendWindowsPath=false\n";

/// The systemd drop-in inside the distro that sets the daemon's idle timeout ([`idle_dropin`]).
pub const IDLE_DROPIN: &str = "/etc/systemd/system/propel.service.d/wsl-idle.conf";

/// The [`IDLE_DROPIN`] for `t`: it overrides the unit's `ExecStart` to add `--idle-exit T`, or
/// (`off`) records that there is no timeout. No `--idle-poweroff`: the distro stops by itself
/// once the daemon (and so its holder) ends.
pub fn idle_dropin(t: IdleTimeout) -> String {
    idle_dropin_with(
        "# Written by propel on Windows; change it with: propel-engine vm config --idle-timeout DUR|off\n",
        "# Idle timeout off: the propel distro runs until propel-engine vm stop.\n",
        "# After {d} with no instance, build, disk tier or request, the daemon shuts down\n\
         # cleanly and the propel distro stops; the next command starts it again.\n",
        "",
        t,
    )
}

/// Shell (as root) that writes [`idle_dropin`] in place, atomically.
pub fn write_idle(t: IdleTimeout) -> String {
    write_dropin(IDLE_DROPIN, &idle_dropin(t))
}

/// What `propel-engine vm config --idle-timeout` runs inside the distro, as root: the drop-in, then
/// the daemon restarted on it.
pub fn idle_script(t: IdleTimeout) -> String {
    format!(
        "set -e; {}; systemctl daemon-reload; {}; systemctl restart propel.service",
        write_idle(t),
        boot_idle(t)
    )
}

/// What [`INSTALL_SCRIPT`] checks first: systemd runs in the distro (the daemon is its
/// service), which needs a WSL that boots it (`/etc/wsl.conf`, WSL 0.67.6 or later).
pub const SYSTEMD_CHECK: &str = r#"[ -d /run/systemd/system ] || { echo 'systemd is not running in the propel distro: /etc/wsl.conf needs [boot] systemd=true (run "wsl --update", then "propel-engine setup" again)' >&2; exit 1; };"#;

/// What runs inside the distro, as root, after the binary is piped to [`GUEST_STAGING`]:
/// `wsl/install.sh`, the Lima VM's `lima/install.sh` with WSL's drop-in, after
/// [`SYSTEMD_CHECK`] (a test holds the two scripts to that).
pub const INSTALL_SCRIPT: &str = include_str!("../../../wsl/install.sh");

/// What a holder session runs ([`WslBridge`]'s `start_vm`): start the daemon, then stay as long
/// as it runs (one holder at a time, by a lock in `/run`), so WSL keeps the distro up exactly
/// that long. Every holder starts the daemon first, lock or not: one spawned while the last
/// holder is still in its `sleep` after an idle exit would otherwise leave nothing started. It
/// then waits for the lock longer than a holder's poll, so a holder that saw the daemon gone
/// hands over, and one that sees it back keeps holding (the newcomer leaves). Only a state that
/// means the daemon runs or is getting there holds: anything else (`inactive`, `failed`, an
/// empty answer from a systemd that isn't up) ends the holder, never keeps the distro up for
/// nothing.
pub const HOLD_SCRIPT: &str = "systemctl start propel.service; \
     exec 9>/run/propel-hold.lock; flock -w 10 9 || exit 0; \
     while :; do case $(systemctl is-active propel.service) in active|activating|deactivating|reloading|refreshing) ;; *) exit 0;; esac; sleep 5; done";

/// What receives the daemon's binary on stdin ([`WslBridge`]'s `install`): written to
/// [`GUEST_STAGING`], then checked against the payload's `sha256`, so a pipe cut short never
/// installs a truncated binary.
pub fn stage_script(sha256: &str) -> String {
    format!("cat > {GUEST_STAGING} && echo '{sha256}  {GUEST_STAGING}' | sha256sum -c --quiet -")
}

/// What reads the distro's `/etc/wsl.conf` against [`WSL_CONF`] and writes it if it differs,
/// printing `changed` then (WSL reads it when the distro starts).
pub fn wsl_conf_script() -> String {
    let lines: Vec<String> = WSL_CONF.lines().map(|l| format!("'{l}'")).collect();
    format!(
        "want=$(printf '%s\\n' {l}); [ \"$(cat /etc/wsl.conf 2>/dev/null)\" = \"$want\" ] || {{ printf '%s\\n' {l} > /etc/wsl.conf.new; mv /etc/wsl.conf.new /etc/wsl.conf; echo changed; }}",
        l = lines.join(" ")
    )
}

/// What to suggest when the daemon runs out of memory for another instance: WSL2 sizes its VM
/// from `.wslconfig`.
pub const WSL_MEMORY_HINT: &str =
    "set memory=12GB under [wsl2] in %UserProfile%\\.wslconfig, then `wsl --shutdown`";

/// How `wsl --install` is suggested when WSL 2 is missing.
pub const INSTALL_WSL: &str =
    "`wsl --install --no-distribution` (as administrator), reboot, then `propel-engine setup`";

/// Runs `wsl.exe`.
pub trait Wslctl: Send + Sync {
    /// `wsl.exe ARGS` with `input` on its stdin (none: empty) and its output captured: stdout
    /// on success, else an error carrying the tail of its output.
    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<String>;
    /// [`Wslctl::run`], killed after `limit` (a session into a stalled distro never ends).
    fn run_within(&self, args: &[&str], limit: Duration) -> Result<String> {
        let _ = limit;
        self.run(args, None)
    }
    /// `wsl.exe ARGS` on this terminal (`vm shell`): its exit status.
    fn attach(&self, args: &[&str]) -> Result<i32>;
    /// `wsl.exe ARGS`, detached: it outlives this process (the holder session).
    fn spawn(&self, args: &[&str]) -> Result<()>;
}

/// The real `wsl.exe`.
#[derive(Debug, Clone)]
pub struct RealWslctl {
    /// `wsl.exe` in `%SystemRoot%\System32` ([`propel_core::windows::system_exe`]), unless a
    /// test names a stub.
    pub program: PathBuf,
}

impl Default for RealWslctl {
    fn default() -> Self {
        RealWslctl {
            program: propel_core::windows::system_exe("wsl.exe"),
        }
    }
}

/// `wsl.exe ARGS` for an error message: a long argument (a script) shortened.
pub fn show_args(args: &[&str]) -> String {
    args.iter()
        .map(|a| {
            if a.chars().count() > 60 {
                format!("{}…", a.chars().take(40).collect::<String>())
            } else {
                (*a).to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `wsl.exe` missing: WSL isn't installed.
/// [`not_installed`]'s message: what [`WslBridge::tool_missing`] knows it by.
const NOT_INSTALLED: &str = "wsl.exe is not available: Windows Subsystem for Linux isn't installed";

pub(crate) fn not_installed() -> PropelError {
    PropelError::EnvUnsupported {
        message: NOT_INSTALLED.into(),
        remedy: Some(INSTALL_WSL.into()),
    }
}

/// `system_root` if it is an absolute directory, else the temp directory.
fn windows_cwd(system_root: Option<&std::ffi::OsStr>) -> PathBuf {
    system_root
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// Where every `wsl.exe` runs: `%SystemRoot%` (else the temp directory) on Windows, `/`
/// elsewhere (the tests' stubs). A Windows process holds its working directory open, so the
/// caller's (or `%LOCALAPPDATA%\propel`'s) could then be neither removed nor renamed while the
/// detached holder ([`HOLD_SCRIPT`]) lives — `uninstall --purge` among them.
fn fixed_cwd() -> PathBuf {
    if cfg!(windows) {
        windows_cwd(std::env::var_os("SystemRoot").as_deref())
    } else {
        PathBuf::from("/")
    }
}

impl RealWslctl {
    /// `wsl.exe` in [`fixed_cwd`].
    fn base(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.current_dir(fixed_cwd());
        c
    }

    /// [`Self::base`] with `WSL_UTF8=1` and no console window.
    fn command(&self, args: &[&str]) -> Command {
        let mut c = self.base();
        c.args(args).env("WSL_UTF8", "1");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            /// No console window flashing up for a captured run.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    }

    fn spawn_error(&self, e: &std::io::Error) -> PropelError {
        if e.kind() == std::io::ErrorKind::NotFound {
            not_installed()
        } else {
            PropelError::Internal(format!("running {}: {e}", self.program.display()))
        }
    }
}

/// A finished `wsl.exe ARGS`: its stdout on success, else an error with its output's tail
/// (`wsl.exe` writes its own errors to stdout).
fn finished(args: &[&str], out: &std::process::Output) -> Result<String> {
    let stdout = decode_output(&out.stdout);
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = decode_output(&out.stderr);
        Err(PropelError::Internal(format!(
            "`wsl.exe {}` failed ({}): {}",
            show_args(args),
            out.status,
            tail_of(&format!("{stdout}\n{stderr}"))
        )))
    }
}

impl Wslctl for RealWslctl {
    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<String> {
        let mut child = self
            .command(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(&e))?;
        // Written on a thread while the output is read: a large input never deadlocks on a full
        // pipe either way.
        let writer = child
            .stdin
            .take()
            .zip(input.map(<[u8]>::to_vec))
            .map(|(mut w, bytes)| {
                std::thread::spawn(move || {
                    use std::io::Write;
                    w.write_all(&bytes)
                })
            });
        let out = child
            .wait_with_output()
            .map_err(|e| PropelError::Internal(format!("waiting for `wsl.exe {}`: {e}", show_args(args))))?;
        let written = writer.map(|w| {
            w.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the writer panicked")))
        });
        // A failed `wsl.exe` (a distro that wouldn't start) stops reading its stdin: its own
        // message is the error, not the broken pipe that follows from it.
        let stdout = finished(args, &out)?;
        if let Some(Err(e)) = written {
            return Err(PropelError::Internal(format!(
                "writing to `wsl.exe {}`: {e}",
                show_args(args)
            )));
        }
        Ok(stdout)
    }

    fn run_within(&self, args: &[&str], limit: Duration) -> Result<String> {
        let out = crate::bridge::output_within(
            self.command(args),
            limit,
            &format!("`wsl.exe {}`", show_args(args)),
            |e| self.spawn_error(e),
        )?;
        finished(args, &out)
    }

    fn attach(&self, args: &[&str]) -> Result<i32> {
        let mut c = self.base();
        c.args(args);
        let st = c.status().map_err(|e| self.spawn_error(&e))?;
        Ok(crate::bridge::exit_code(st))
    }

    fn spawn(&self, args: &[&str]) -> Result<()> {
        let mut c = self.command(args);
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            /// Not attached to this console (it outlives it), in a process group of its own
            /// (Ctrl-C here doesn't end it).
            const DETACHED: u32 = 0x0000_0008 | 0x0000_0200 | 0x0800_0000;
            /// Out of this process's job: an SSH session or a terminal that kills its job on
            /// close would end the holder, and WSL would stop the distro under live instances.
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            const ERROR_ACCESS_DENIED: i32 = 5;
            c.creation_flags(DETACHED | CREATE_BREAKAWAY_FROM_JOB);
            match c.spawn() {
                // A job that forbids breaking away: detached inside it, as well as it can be.
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                    c.creation_flags(DETACHED);
                }
                r => return r.map(drop).map_err(|e| self.spawn_error(&e)),
            }
        }
        // Never waited for: it runs as long as the daemon does.
        c.spawn().map(drop).map_err(|e| self.spawn_error(&e))
    }
}

/// The states `wsl --list --verbose` prints on an English Windows.
pub const KNOWN_STATES: [&str; 5] = ["running", "stopped", "installing", "converting", "uninstalling"];

/// `state` is one of [`KNOWN_STATES`] (any case): not localized.
pub fn known_state(state: &str) -> bool {
    KNOWN_STATES.contains(&state.to_lowercase().as_str())
}

/// The distro as `wsl --list --verbose` lists it: [`Machine`] (no shape: WSL2 sizes its VM).
/// `running` is the list's say when it is in English; a localized state is decided by
/// `running_names` (`wsl --list --running --quiet`, which is never localized), and its status
/// is then `running` or `stopped` (what `vm status` and the doctor decide on), never the
/// localized word.
pub fn machine_of(d: &WslDistro, running_names: Option<&[String]>) -> Machine {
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
    Machine {
        status: state,
        running,
        asleep: !running && !busy,
        cpus: None,
        memory: None,
        disk: None,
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
    /// Where the API is reached: [`crate::ctx::WSL_API`].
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
            Payload::embedded_x86_64(),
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
            api: crate::ctx::WSL_API.to_owned(),
            wslctl,
            transport,
            rootfs: RootfsPin::pinned(),
            payload,
            build_id: build_id.to_owned(),
            timing: Timing::default(),
        }
    }

    /// The `propel` distro as `wsl --list --verbose` lists it, if it exists. A failing list is
    /// none (`wsl --list` fails when no distro exists), except when `wsl.exe` itself is missing
    /// or the distro's disk is there: then WSL itself failed (its service, a transient error),
    /// and that is the error, never "not set up" (which `setup` would answer with an import).
    pub fn distro(&self) -> Result<Option<WslDistro>> {
        let text = match self.wslctl.run(&["--list", "--verbose"], None) {
            Ok(t) => t,
            Err(e @ PropelError::EnvUnsupported { .. }) => return Err(e),
            Err(e) if self.distro_dir.join(DISK).exists() => return Err(e),
            Err(_) => return Ok(None),
        };
        Ok(parse_list_verbose(&text).into_iter().find(|d| d.name == DISTRO))
    }

    /// `wsl.exe -d propel -u root --cd / --exec sh -c SCRIPT`: no shell on the Windows side.
    fn root(script: &str) -> Vec<&str> {
        let mut args = AS_ROOT.to_vec();
        args.extend(["--exec", "sh", "-c", script]);
        args
    }

    /// `script` in the distro as root (starting it if it is stopped).
    pub fn run_root(&self, script: &str, input: Option<&[u8]>) -> Result<String> {
        self.wslctl.run(&Self::root(script), input)
    }

    /// WSL 2 is installed: `wsl --version` answers (the inbox WSL 1 of an old Windows 10
    /// doesn't know it), at 2.0 or later.
    pub fn check_wsl(&self) -> Result<String> {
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
            Some(v) if v >= propel_core::windows::MIN_WSL => Ok(line.to_owned()),
            _ => Err(PropelError::EnvUnsupported {
                message: format!("WSL {line:?} is too old: propel-engine needs WSL 2.0 or later"),
                remedy: Some("`wsl --update`, then `propel-engine setup`".into()),
            }),
        }
    }

    /// The pinned rootfs in the cache (downloaded and verified unless it already is).
    pub fn rootfs(&self, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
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

    /// The token mirrored on this host, if any.
    fn cached_token(&self) -> Option<String> {
        std::fs::read_to_string(self.token_path())
            .ok()
            .and_then(|t| crate::ctx::clean_token(&t))
    }

    /// The distro's `/etc/wsl.conf` set to [`WSL_CONF`]; `true` when it changed (the distro
    /// must restart to read it).
    fn configure(&self) -> Result<bool> {
        Ok(self.run_root(&wsl_conf_script(), None)?.contains("changed"))
    }

    fn path_arg(p: &Path) -> Result<&str> {
        p.to_str()
            .ok_or_else(|| PropelError::InvalidArgument(format!("{}: not a UTF-8 path", p.display())))
    }
}

impl VmBridge for WslBridge {
    fn name(&self) -> &'static str {
        DISTRO
    }

    fn kind(&self) -> &'static str {
        "WSL distro"
    }

    fn tool(&self) -> &'static str {
        "WSL"
    }

    fn starting(&self) -> String {
        format!("Starting the {DISTRO} distro (WSL2, a few seconds)…")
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

    fn arch(&self) -> &'static str {
        "linux-x86_64"
    }

    fn dist_target(&self) -> &'static str {
        "x86_64-pc-windows-msvc"
    }

    fn memory_hint(&self) -> &'static str {
        WSL_MEMORY_HINT
    }

    fn idle_end(&self) -> &'static str {
        "stop"
    }

    fn endpoint(&self) -> Target {
        Target::Tcp {
            addr: self.api.clone(),
            token: self.cached_token(),
        }
    }

    fn host(&self) -> String {
        format!("http://{}", self.api)
    }

    /// One `GET /v1/health`; a `401` (the distro was set up again, with a new token) mirrors
    /// the token again and asks once more.
    fn health(&self) -> Result<Health> {
        let get = || {
            self.client()
                .with_timeout(self.timing.probe)
                .get::<Health>("/v1/health")
        };
        match get() {
            Err(e) if e.code() == propel_proto::ErrorCode::Unauthorized => {
                self.mirror_token()?;
                get()
            }
            r => r,
        }
    }

    fn lock_path(&self) -> PathBuf {
        self.home.join(BRIDGE_LOCK)
    }

    fn token_path(&self) -> PathBuf {
        self.home.join(TOKEN_FILE)
    }

    fn api_url(&self) -> String {
        self.host()
    }

    /// The rootfs download (and a crashed download's temp files), then the cache directory and
    /// the distro's directory if that left them empty. Never a directory with what else is in
    /// it: under a `PROPEL_HOME` of the user's choosing they may hold the user's files.
    fn purge_state(&self) -> Result<Vec<PathBuf>> {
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

    /// `wsl.exe` missing ([`not_installed`]; not an old WSL, whose remedy is the same).
    fn tool_missing(&self, e: &PropelError) -> bool {
        matches!(e, PropelError::EnvUnsupported { message, .. } if message == NOT_INSTALLED)
    }

    /// The distro is registered with WSL, not kept in this client's directory.
    fn vm_outlives_home(&self) -> bool {
        true
    }

    /// The distro, if it exists. A WSL 1 distro can't run the daemon (no systemd, no KVM).
    fn machine(&self) -> Result<Option<Machine>> {
        let Some(d) = self.distro()? else {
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
        Ok(Some(machine_of(&d, names.as_deref())))
    }

    /// Spawns the holder ([`HOLD_SCRIPT`]), which starts the distro and the daemon in it.
    fn start_vm(&self) -> Result<()> {
        self.wslctl.spawn(&Self::root(HOLD_SCRIPT))
    }

    fn stop_vm(&self) -> Result<()> {
        self.wslctl.run(&["--terminate", DISTRO], None).map(drop)
    }

    /// `wsl --unregister propel` (the distro and its disk), then its directory, which
    /// `--unregister` leaves behind, empty. Only if empty: under a `PROPEL_HOME` of the user's
    /// choosing it may be a directory of theirs (other distros' disks), never removed with
    /// what's in it.
    fn delete_vm(&self) -> Result<()> {
        self.wslctl.run(&["--unregister", DISTRO], None)?;
        remove_empty_dir(&self.distro_dir).map(drop)
    }

    /// The mirrored token. The rootfs download stays cached: `propel-engine setup` imports it
    /// again.
    fn local_files(&self) -> Vec<PathBuf> {
        vec![self.token_path()]
    }

    fn shell(&self, command: &[String]) -> Result<()> {
        let mut args = AS_ROOT.to_vec();
        if !command.is_empty() {
            args.push("--exec");
            args.extend(command.iter().map(String::as_str));
        }
        crate::exit_with(self.wslctl.attach(&args)?);
        Ok(())
    }

    /// WSL2 sizes the VM all its distros share from `.wslconfig`: nothing to change here.
    fn reshape(
        &self,
        _m: &Machine,
        _cpus: Option<u32>,
        _memory: Option<u32>,
        _disk: Option<u32>,
        _say: &mut dyn FnMut(&str),
    ) -> Result<()> {
        Err(PropelError::InvalidArgument(
            "WSL2 sizes the VM its distros share: set processors= and memory= under [wsl2] in %UserProfile%\\.wslconfig, then `wsl --shutdown` (the disk grows by itself)"
                .into(),
        ))
    }

    /// Sets the daemon's idle timeout ([`idle_script`]) and restarts it on it, then spawns a
    /// holder: the old one keeps holding through the restart if it sees the daemon back, else
    /// the new one takes over ([`HOLD_SCRIPT`]).
    fn set_idle_timeout(&self, t: IdleTimeout) -> Result<()> {
        self.run_root(&idle_script(t), None)?;
        self.start_vm()
    }

    fn diagnose(&self) -> Option<String> {
        self.wslctl
            .run_within(&Self::root(DIAGNOSE_SCRIPT), DIAGNOSE_LIMIT)
            .ok()
    }

    /// Pipes the payload to [`GUEST_STAGING`] (checked against its sha256, [`stage_script`]),
    /// runs [`INSTALL_SCRIPT`], and holds the distro for the restarted daemon: three sessions, no
    /// file on Windows.
    fn install(&self) -> Result<()> {
        let bytes = self.require_payload()?;
        let sha = self.payload.sha256.unwrap_or_default();
        self.run_root(&stage_script(sha), Some(bytes))?;
        self.run_root(INSTALL_SCRIPT, None)?;
        self.start_vm()
    }

    /// Copies the daemon's API token to `%LOCALAPPDATA%\propel\api-token` (a per-user
    /// directory; `0600` where modes exist).
    fn mirror_token(&self) -> Result<PathBuf> {
        let t = self.run_root(&format!("cat {GUEST_TOKEN}"), None)?;
        let t = t.trim();
        if t.is_empty() {
            return Err(PropelError::Internal(format!("{DISTRO}:{GUEST_TOKEN} is empty")));
        }
        let p = self.token_path();
        propel_core::fsx::write_atomic(&p, format!("{t}\n").as_bytes(), 0o600)?;
        Ok(p)
    }

    fn status_of(&self, m: Option<&Machine>) -> VmStatus {
        VmStatus {
            distro_dir: Some(self.distro_dir.clone()),
            api: Some(format!("http://{}", self.api)),
            ..crate::bridge::base_status(DISTRO, m)
        }
    }

    /// Nothing answered: the daemon isn't socket-activated here, so a running distro has its
    /// service started too (a holder), then the wait.
    fn recover(&self, say: &mut dyn FnMut(&str)) -> Result<Health> {
        match self.machine()? {
            None => Err(self.not_set_up()),
            Some(m) if !m.running => {
                say(&self.starting());
                self.start_vm()?;
                self.wait_healthy()
            }
            Some(_) => {
                say(&format!("Starting the propel daemon in {DISTRO}…"));
                self.start_vm()?;
                self.wait(Some(say))
            }
        }
    }

    /// With the backend: whether KVM works in the distro is the user's switch here.
    fn daemon_info(&self, h: Health) -> DaemonInfo {
        DaemonInfo {
            current: h.build_id == self.build_id,
            backend: Some(h.backend.as_str().to_owned()),
            version: h.version,
            build_id: h.build_id,
            instances: h.instances,
            prepares_in_flight: h.prepares_in_flight,
        }
    }

    /// `propel-engine setup` on Windows (spec §5.6): WSL 2 checked, the pinned rootfs downloaded
    /// and imported as the `propel` distro (WSL 2), its `wsl.conf` set (systemd), this build's
    /// daemon installed (`propel-engine setup` inside picks Firecracker where the distro has KVM,
    /// else gVisor), its token mirrored. A second run with everything in place changes nothing (two
    /// `wsl.exe` calls, one health request). `shape` is the Lima VM's: WSL2 sizes its own.
    fn setup(&self, _shape: VmShape, force: bool, say: &mut dyn FnMut(&str)) -> Result<SetupReport> {
        let t0 = Instant::now();
        self.require_payload()?;
        self.check_wsl()?;
        let _lock = self.lock()?;
        let mut created = false;
        let m = match self.machine()? {
            Some(m) => m,
            None => {
                let rootfs = self.rootfs(say)?;
                say(&format!("Creating the {DISTRO} distro (WSL 2, Ubuntu 24.04)…"));
                std::fs::create_dir_all(&self.distro_dir)
                    .map_err(|e| PropelError::io("create", &self.distro_dir, e))?;
                self.wslctl.run(
                    &[
                        "--import",
                        DISTRO,
                        Self::path_arg(&self.distro_dir)?,
                        Self::path_arg(&rootfs)?,
                        "--version",
                        "2",
                    ],
                    None,
                )?;
                created = true;
                self.machine()?.ok_or_else(|| {
                    PropelError::Internal(format!("`wsl --import` succeeded but {DISTRO} isn't listed"))
                })?
            }
        };
        let mut running = m.running;
        if self.configure()? {
            // WSL reads wsl.conf at the distro's start: the next session boots systemd.
            self.stop_vm()?;
            running = false;
        }
        // Stopped before this run (or for wsl.conf): this run starts it (the install does, for
        // a new distro).
        let started = !running;
        if started && !created {
            say(&self.starting());
            self.start_vm()?;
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
            elapsed_ms: crate::bridge::elapsed_ms(t0),
        })
    }
}

#[cfg(test)]
mod tests;
