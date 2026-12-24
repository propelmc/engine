//! Everything a command reads from the machine, injected so CLI tests run in-process against a
//! fake host: the probe, `$PROPEL_HOME`, the system root, the runtime and instance dirs, the
//! command runner, the HTTP transport and the asset provider.

use propel_core::assets::download::{Transport, UreqTransport};
use propel_core::assets::{AssetProvider, GuestPayload};
use propel_core::macos::MacFacts;
use propel_core::probe::HostFacts;
use propel_core::setup::{RealRunner, Runner, SystemPaths};
use propel_core::windows::WinFacts;
use propel_core::{PropelError, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What the host probe returns: Linux facts, or the macOS or Windows client's requirements.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostSnapshot {
    Linux(Box<HostFacts>),
    Macos(MacFacts),
    Windows(WinFacts),
}

/// Where the Windows client reaches its daemon: WSL2 forwards the distro's loopback listener
/// (`propel-engine serve --http 127.0.0.1:7171`) to Windows' own loopback.
pub const WSL_API: &str = crate::cli::DEFAULT_HTTP;

/// `PROPEL_FAKE_PROBE=<file>`: a JSON [`HostSnapshot`] replacing the real probe — the "fake
/// probe" of spec §7.2 IT-12, for exercising refusal paths on hosts that don't have them.
pub const FAKE_PROBE_ENV: &str = "PROPEL_FAKE_PROBE";

pub struct Ctx {
    /// `None`: probe the real host.
    pub fake_probe: Option<HostSnapshot>,
    pub propel_home: PathBuf,
    pub system: SystemPaths,
    pub runner: Box<dyn Runner>,
    pub transport: Arc<dyn Transport>,
    pub is_root: bool,
    /// The binary the systemd unit runs.
    pub exe: PathBuf,
    pub sudo_user: Option<String>,
    /// The guest payload rootfs builds use (the embedded one; tests inject a non-stub init).
    pub payload: fn() -> Result<GuestPayload>,
    /// Replaces the lock's provider (tests).
    pub provider: Option<Box<dyn AssetProvider>>,
    /// The runtime dir (tmpfs: staging, hot tier, slot locks): `$PROPEL_RUN_DIR`, else
    /// `/run/propel`.
    pub run_dir: PathBuf,
    /// `$PROPEL_API_TOKEN`: the bearer token for `--host` (otherwise read from the token file).
    pub api_token: Option<String>,
    /// Start a session daemon when none answers on the default socket (root on Linux, and
    /// [`Ctx::native`]).
    pub autostart: bool,
    /// The bridge to the daemon's VM: `Some` on macOS (Lima, `propel-vm`, spec §5.5) and Windows
    /// (WSL2, the `propel` distro, spec §5.6); `None` on Linux, where it runs natively.
    pub bridge: Option<Arc<dyn crate::bridge::VmBridge>>,
    /// This Mac runs the daemon itself ([`crate::native`]): commands pass the bridge by, which is
    /// then only there for a VM an earlier setup left ([`Ctx::daemon_bridge`]).
    pub native: bool,
    /// Where a command without `--host` reaches the daemon when there is no bridge: `None` is
    /// the Unix socket in the run dir; an `ADDR` is its token-authenticated TCP listener (Windows
    /// has no Unix socket to the daemon: the CLI's tests serve their fake daemon there on TCP).
    pub local_http: Option<String>,
}

impl std::fmt::Debug for Ctx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ctx")
            .field("fake_probe", &self.fake_probe.is_some())
            .field("propel_home", &self.propel_home)
            .field("system", &self.system)
            .field("is_root", &self.is_root)
            .field("bridge", &self.bridge)
            .finish_non_exhaustive()
    }
}

/// `$PROPEL_HOME`: `/var/lib/propel` for the Linux daemon (T2), `~/.propel` on macOS,
/// `%LOCALAPPDATA%\propel` on Windows (`user_home` is `%LOCALAPPDATA%` there, [`user_home`]).
/// A relative override is made absolute: the path ends up in systemd units and the installed
/// record. With no `user_home` either, Windows' is absolute too (the current directory's
/// `propel`), so the distro and the token never move with the working directory.
pub fn default_home(env_home: Option<PathBuf>, user_home: Option<PathBuf>) -> PathBuf {
    if let Some(h) = env_home.filter(|h| !h.as_os_str().is_empty()) {
        return std::path::absolute(&h).unwrap_or(h);
    }
    if cfg!(target_os = "macos") {
        user_home.unwrap_or_else(|| PathBuf::from("~")).join(".propel")
    } else if cfg!(windows) {
        let base = user_home.unwrap_or_else(|| PathBuf::from("."));
        std::path::absolute(&base).unwrap_or(base).join("propel")
    } else {
        // The daemon's state directory, the one the unit names and a purge removes.
        Path::new("/").join(propel_core::setup::STATE_DIR)
    }
}

/// What the daemon keeps while it runs: `/run/propel`, which a restart empties; on macOS, where the
/// daemon is the user's and no such place exists, `run` in `$PROPEL_HOME`.
pub fn default_run(propel_home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        propel_home.join("run")
    } else {
        PathBuf::from(propel_core::store::RUN_DIR)
    }
}

/// The home and the run directory in `var`'s environment, each by its one real name, whatever links they were
/// reached by (`/tmp` is one on a Mac, and a home on another disk often is). Snapshots and the VM state in them
/// record paths in there, which are compared, and opened, as they were written.
pub fn dirs(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> (PathBuf, PathBuf) {
    use propel_core::fsx::real_path;
    let named = |k: &str| var(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = real_path(&default_home(named("PROPEL_HOME"), user_home(&var)));
    let run = match named("PROPEL_RUN_DIR") {
        // Absolute: a daemon that a command starts works elsewhere.
        Some(dir) => std::path::absolute(&dir).unwrap_or(dir),
        None => default_run(&home),
    };
    (home, real_path(&run))
}

/// A token as read from the environment or a file: no surrounding whitespace (a `$(cat FILE)`'s
/// `\r\n`) or BOM (a file Notepad saved), which would end up in the `Authorization` header;
/// `None` when nothing is left.
pub fn clean_token(t: &str) -> Option<String> {
    let t = t.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
    (!t.is_empty()).then(|| t.to_owned())
}

/// The per-user directory `$PROPEL_HOME` defaults under: `$HOME`, or on Windows
/// `%LOCALAPPDATA%`, else `%USERPROFILE%\AppData\Local` (an SSH session or a service may lack
/// `LOCALAPPDATA`; never a relative path).
pub fn user_home(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let get = |k: &str| var(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        get("LOCALAPPDATA").or_else(|| get("USERPROFILE").map(|p| p.join("AppData").join("Local")))
    } else {
        get("HOME")
    }
}

/// The bridge this build uses, if any: Lima on macOS, WSL2 on Windows.
fn platform_bridge(propel_home: &Path) -> Option<Arc<dyn crate::bridge::VmBridge>> {
    let build = env!("PROPEL_BUILD_ID_RESOLVED");
    if cfg!(target_os = "macos") {
        Some(Arc::new(crate::lima::Bridge::real(propel_home, build)))
    } else if cfg!(windows) {
        Some(Arc::new(crate::wsl::WslBridge::real(propel_home, build)))
    } else {
        None
    }
}

/// How much a command needs to know about the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeDepth {
    /// Facts only (setup).
    Quick,
    /// Plus the root-only hugepage trial, so the backing decision sees the real pool (serve).
    Backing,
    /// Plus the kernel-log scan (doctor).
    Full,
}

impl Ctx {
    /// The real machine (plus the `PROPEL_HOME` / `PROPEL_FAKE_PROBE` overrides).
    pub fn from_env() -> Result<Ctx> {
        let fake_probe = match std::env::var_os(FAKE_PROBE_ENV).filter(|v| !v.is_empty()) {
            Some(p) => Some(load_fake_probe(&PathBuf::from(p))?),
            None => None,
        };
        let (propel_home, run_dir) = dirs(|k| std::env::var_os(k));
        let native = crate::native::installed(&propel_home);
        Ok(Ctx {
            fake_probe,
            bridge: platform_bridge(&propel_home),
            local_http: cfg!(windows).then(|| WSL_API.to_owned()),
            propel_home,
            system: SystemPaths::default(),
            runner: Box::new(RealRunner),
            transport: Arc::new(UreqTransport::default()),
            is_root: propel_core::is_root(),
            exe: std::env::current_exe()
                .and_then(|p| p.canonicalize())
                .unwrap_or_else(|_| PathBuf::from("/usr/local/bin/propel-engine")),
            sudo_user: std::env::var("SUDO_USER").ok(),
            payload: GuestPayload::embedded,
            provider: None,
            run_dir,
            api_token: std::env::var("PROPEL_API_TOKEN")
                .ok()
                .and_then(|t| clean_token(&t)),
            autostart: native || (cfg!(target_os = "linux") && propel_core::is_root()),
            native,
        })
    }

    /// A context under `dir` for tests: no real probe, no root, no network, every path inside
    /// `dir`. Tests override what they exercise with struct-update syntax.
    #[cfg(test)]
    pub(crate) fn for_tests(dir: &Path) -> Ctx {
        Ctx {
            fake_probe: None,
            propel_home: dir.join("home"),
            system: SystemPaths {
                sysroot: dir.join("sys"),
            },
            runner: Box::new(RealRunner),
            transport: Arc::new(UreqTransport::default()),
            is_root: false,
            exe: PathBuf::from("/usr/local/bin/propel-engine"),
            sudo_user: None,
            payload: GuestPayload::embedded,
            provider: None,
            run_dir: dir.join("run"),
            api_token: None,
            autostart: false,
            native: false,
            bridge: None,
            local_http: None,
        }
    }

    /// The bridge the daemon is reached through, if it is reached through one.
    pub fn daemon_bridge(&self) -> Option<&Arc<dyn crate::bridge::VmBridge>> {
        self.bridge.as_ref().filter(|_| !self.native)
    }

    /// The bridge's own directory, which its first setup makes.
    pub fn bridge_home(&self) -> Option<PathBuf> {
        let lock = self.bridge.as_ref()?.lock_path();
        lock.parent().map(Path::to_path_buf)
    }

    /// The snapshot store.
    pub fn store(&self) -> propel_core::store::Store {
        propel_core::store::Store::new(&self.propel_home, &self.run_dir)
    }

    /// The run directory of a Linux host's daemon, whatever this process was given: the host's lock is in it
    /// ([`propel_core::store::Store::claim_host`]).
    pub fn host_run(&self) -> PathBuf {
        self.system.path(propel_core::setup::RUNTIME_DIR)
    }

    /// Where VM instance directories live (spawned instances, builds and debug boots): the one
    /// directory the hugepage accounting reads.
    pub fn instances_dir(&self) -> PathBuf {
        propel_core::store::instances_dir(&self.run_dir)
    }

    pub fn probe(&self, depth: ProbeDepth) -> HostSnapshot {
        if let Some(f) = &self.fake_probe {
            return f.clone();
        }
        real_probe(depth, &self.pools_run())
    }

    /// The run directory that says who has the host's huge pages: that of the daemon that runs, which may
    /// have been given another than this process.
    fn pools_run(&self) -> PathBuf {
        let host = self.host_run();
        propel_core::store::Store::new(&host, &host)
            .holder()
            .ok()
            .flatten()
            .and_then(|h| h.daemon)
            .map_or_else(|| self.run_dir.clone(), |d| d.run)
    }
}

#[cfg(target_os = "linux")]
fn real_probe(depth: ProbeDepth, run_dir: &Path) -> HostSnapshot {
    use propel_core::probe::{CollectOptions, collect};
    let trial = match depth {
        ProbeDepth::Quick => 0,
        ProbeDepth::Backing | ProbeDepth::Full => propel_core::backing::min_pool_pages(),
    };
    HostSnapshot::Linux(Box::new(collect(CollectOptions {
        hugepage_trial_pages: trial,
        hugepage_floor_pages: propel_core::backing::instance_pool_pages(),
        run_dir: Some(run_dir.to_path_buf()),
        dmesg: depth == ProbeDepth::Full,
    })))
}

#[cfg(windows)]
fn real_probe(_depth: ProbeDepth, _run_dir: &Path) -> HostSnapshot {
    HostSnapshot::Windows(propel_core::windows::collect())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn real_probe(depth: ProbeDepth, _run_dir: &Path) -> HostSnapshot {
    HostSnapshot::Macos(propel_core::macos::collect(depth == ProbeDepth::Full))
}

pub fn load_fake_probe(p: &std::path::Path) -> Result<HostSnapshot> {
    let text = std::fs::read(p)
        .map_err(|e| PropelError::InvalidArgument(format!("{FAKE_PROBE_ENV}={}: {e}", p.display())))?;
    serde_json::from_slice(&text)
        .map_err(|e| PropelError::InvalidArgument(format!("{FAKE_PROBE_ENV}={}: {e}", p.display())))
}
