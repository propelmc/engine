//! A fake daemon for the CLI's tests: the real listeners (Unix socket and token-authenticated
//! TCP) in front of [`FakeBackend`], under a temp dir whose [`Ctx::for_tests`] context finds
//! it on the default socket.

use crate::Ctx;
use propel_core::Result;
use propel_core::assets::installed::InstalledFile;
use propel_core::assets::{
    AssetPlan, AssetProvider, AssetStore, DownloadStats, GuestPayload, Progress, ProviderKind, RuntimeAssets,
};
use propel_core::daemon::fake::FakeBackend;
use propel_core::daemon::listen::{ListenConfig, TOKEN_FILE, run_until};
use propel_proto::ErrorBody;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub struct Run {
    pub code: u8,
    pub out: String,
    pub err: String,
}

impl Run {
    pub fn json(&self) -> Value {
        json(&self.out)
    }

    /// The `--json` error body: stderr's last line (progress may come before it).
    pub fn error(&self) -> ErrorBody {
        serde_json::from_str(self.err.trim().lines().last().unwrap_or_default())
            .unwrap_or_else(|e| panic!("stderr is not an error body ({e}): {}", self.err))
    }
}

/// A temp dir whose path is short enough for the sockets of a run directory in it
/// ([`propel_core::store::run_dir_fits`]): a Mac's own place for them isn't.
pub fn short_dir() -> tempfile::TempDir {
    if cfg!(target_os = "macos") {
        tempfile::tempdir_in("/tmp").unwrap()
    } else {
        tempfile::tempdir().unwrap()
    }
}

/// The record `setup --backend hvf` leaves in `home`, by which a Mac runs Propel itself.
#[cfg(unix)]
pub fn set_up(home: &Path) {
    let record =
        propel_core::assets::AssetStore::new(home).installed_lock_for(propel_proto::api::BackendId::Hvf);
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(record, "{}").unwrap();
}

/// Colour on both streams, nothing redrawn (what a test can capture).
pub const COLOR: crate::ui::Term = crate::ui::Term {
    color_out: true,
    color_err: true,
    live_err: false,
    width: 80,
};

pub fn json(s: &str) -> Value {
    serde_json::from_str(s.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {s}"))
}

/// `propel-engine ARGS` with context `ctx`.
pub fn run_ctx(ctx: impl FnOnce() -> propel_core::Result<Ctx>, args: &[&str]) -> Run {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::run_with(
        std::iter::once("propel-engine").chain(args.iter().copied()),
        ctx,
        &mut out,
        &mut err,
    );
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

pub struct Daemon {
    pub dir: tempfile::TempDir,
    pub fake: Arc<FakeBackend>,
    /// The token-authenticated TCP listener.
    pub http: SocketAddr,
    pub token: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<propel_core::Result<propel_core::daemon::listen::ExitReason>>>,
}

impl Daemon {
    pub fn start() -> Daemon {
        Daemon::serve(FakeBackend::new(), None, None)
    }

    /// A daemon over `fake`, listening on `unix` (a Lima VM's forwarded socket).
    #[cfg(unix)]
    pub fn start_on(unix: &Path, fake: Arc<FakeBackend>) -> Daemon {
        Daemon::serve(fake, Some(unix), None)
    }

    /// A daemon over `fake` whose API token is the one at `token` (created on its first start):
    /// a WSL distro's daemon, restarted with the token it had.
    pub fn start_with_token(token: &Path, fake: Arc<FakeBackend>) -> Daemon {
        Daemon::serve(fake, None, Some(token))
    }

    fn serve(fake: Arc<FakeBackend>, unix: Option<&Path>, token: Option<&Path>) -> Daemon {
        let dir = short_dir();
        let ctx = Ctx::for_tests(dir.path());
        let cfg = ListenConfig {
            unix: unix.map_or_else(|| ctx.run_dir.join("propel.sock"), Path::to_path_buf),
            http: Some("127.0.0.1:0".parse().unwrap()),
            token_path: token.map_or_else(|| ctx.propel_home.join(TOKEN_FILE), Path::to_path_buf),
            group: None,
            idle_exit: None,
            activation: false,
        };
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (backend, c) = (fake.clone(), cfg.clone());
        let thread = std::thread::spawn(move || {
            run_until(
                backend,
                &c,
                async move {
                    let _ = stop_rx.await;
                },
                move |a| ready_tx.send(a).unwrap(),
            )
        });
        let http = match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(a) => a.expect("with a TCP listener"),
            // The daemon gave up before it listened: its own error says why.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the fake daemon listens: {:?}", thread.join())
            }
            Err(e) => panic!("the fake daemon listens: {e}"),
        };
        Daemon {
            token: std::fs::read_to_string(&cfg.token_path)
                .unwrap()
                .trim()
                .to_owned(),
            dir,
            fake,
            http,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The context of a command against this daemon: its socket, or on Windows (no Unix socket
    /// to a daemon there) its TCP listener with its token.
    pub fn ctx(&self) -> Ctx {
        let ctx = Ctx::for_tests(self.dir.path());
        if cfg!(windows) {
            return Ctx {
                local_http: Some(self.http.to_string()),
                api_token: Some(self.token.clone()),
                ..ctx
            };
        }
        ctx
    }

    /// `propel-engine ARGS` against this daemon (on its default socket).
    pub fn run(&self, args: &[&str]) -> Run {
        run_ctx(|| Ok(self.ctx()), args)
    }

    /// `propel-engine ARGS` on a terminal that shows `term` (colour without a live spinner, say).
    pub fn run_term(&self, args: &[&str], term: crate::ui::Term) -> Run {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::run_term(
            std::iter::once("propel-engine").chain(args.iter().copied()),
            term,
            || Ok(self.ctx()),
            &mut out,
            &mut err,
        );
        Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    /// `propel-engine ARGS` with stdout going to `out`.
    pub fn run_into(&self, args: &[&str], out: &mut dyn std::io::Write) -> (u8, String) {
        let mut err = Vec::new();
        let code = crate::run_with(
            std::iter::once("propel-engine").chain(args.iter().copied()),
            || Ok(self.ctx()),
            out,
            &mut err,
        );
        (code, String::from_utf8(err).unwrap())
    }

    /// The calls the daemon received, in order.
    pub fn calls(&self) -> Vec<String> {
        self.fake.state().calls.clone()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(unix)]
/// The contents of a fake `limactl`'s world.
#[derive(Debug, Default)]
pub struct LimaState {
    pub exists: bool,
    pub running: bool,
    /// `limactl ARGS` per call, in order.
    pub calls: Vec<String>,
    /// A call containing the key fails with the error.
    pub fail: Vec<(&'static str, propel_core::PropelError)>,
    /// What `list` reports instead of `Running`/`Stopped`.
    pub status: Option<&'static str>,
    /// The build id the daemon reports once the install script ran.
    pub installs_build: Option<String>,
    /// How many more `start`s leave the daemon down (a VM whose daemon doesn't answer).
    pub dead_starts: u32,
    /// What `attach` (`vm shell`) exits with.
    pub attach_status: i32,
    /// The guest's API token.
    pub token: String,
    /// `propel.service` crash-looped into `start-limit-hit` ([`FakeLima::crash`]): the daemon is
    /// down, systemd reports both units failed (with `journal`), and a start of the VM brings
    /// it back no more, until the install script resets the units and restarts it.
    pub crashed: bool,
    /// What `journalctl -u propel.service` shows.
    pub journal: Vec<String>,
}

#[cfg(unix)]
/// A scripted `limactl` whose VM "runs" a fake daemon on the bridge's socket: `start` serves it,
/// `stop`/`delete` end it, the install script sets its build id. `list` answers with the real
/// captured `limactl list --json` line (status adjusted).
pub struct FakeLima {
    pub state: std::sync::Mutex<LimaState>,
    pub fake: Arc<FakeBackend>,
    pub socket: std::path::PathBuf,
    daemon: std::sync::Mutex<Option<Daemon>>,
}

#[cfg(unix)]
pub const LIMA_LIST: &str = include_str!("../tests/golden/limactl-list-2.3.1.ndjson");

#[cfg(unix)]
impl FakeLima {
    pub fn new(socket: &Path) -> Arc<FakeLima> {
        Arc::new(FakeLima {
            state: std::sync::Mutex::new(LimaState {
                token: "guest-token".into(),
                ..LimaState::default()
            }),
            fake: FakeBackend::new(),
            socket: socket.to_path_buf(),
            daemon: std::sync::Mutex::new(None),
        })
    }

    /// A VM that exists and runs this daemon (`build`).
    pub fn running(socket: &Path, build: &str) -> Arc<FakeLima> {
        let l = FakeLima::new(socket);
        l.fake.state().build_id = Some(build.into());
        {
            let mut s = l.st();
            s.exists = true;
            s.running = true;
        }
        l.serve();
        l
    }

    pub fn st(&self) -> std::sync::MutexGuard<'_, LimaState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn calls(&self) -> Vec<String> {
        self.st().calls.clone()
    }

    /// Calls that open an SSH session (`copy`, `shell`).
    pub fn ssh_calls(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.starts_with("copy ") || c.starts_with("shell "))
            .count()
    }

    pub fn serve(&self) {
        std::fs::create_dir_all(self.socket.parent().unwrap()).unwrap();
        let mut d = self.daemon.lock().unwrap();
        if d.is_none() {
            *d = Some(Daemon::start_on(&self.socket, self.fake.clone()));
        }
    }

    pub fn halt(&self) {
        self.daemon.lock().unwrap().take();
    }

    /// The daemon exits at start (exit 8) until systemd gives up on it ([`LimaState::crashed`]).
    pub fn crash(&self, journal: &[&str]) {
        {
            let mut s = self.st();
            s.crashed = true;
            s.journal = journal.iter().map(|l| (*l).to_owned()).collect();
        }
        self.halt();
    }

    /// What [`crate::lima::DIAGNOSE_SCRIPT`] prints in this VM.
    fn diagnosis(s: &LimaState) -> String {
        let (svc, sock) = if s.crashed {
            (
                ("failed", "start-limit-hit"),
                ("failed", "service-start-limit-hit"),
            )
        } else {
            (("activating", "success"), ("active", "success"))
        };
        let mut out = format!(
            "Id=propel.service\nActiveState={}\nResult={}\n\nId=propel.socket\nActiveState={}\nResult={}\n{}\n",
            svc.0,
            svc.1,
            sock.0,
            sock.1,
            crate::lima::JOURNAL_MARK
        );
        for l in &s.journal {
            out.push_str(l);
            out.push('\n');
        }
        out
    }
}

#[cfg(unix)]
impl std::fmt::Debug for FakeLima {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeLima")
            .field("socket", &self.socket)
            .finish_non_exhaustive()
    }
}

#[cfg(unix)]
impl crate::lima::Limactl for FakeLima {
    fn run(&self, args: &[&str]) -> propel_core::Result<String> {
        let line = args.join(" ");
        let (start, stop) = {
            let mut s = self.st();
            s.calls.push(line.clone());
            if let Some((_, e)) = s.fail.iter().find(|(k, _)| line.contains(k)) {
                return Err(e.clone());
            }
            match args[0] {
                "list" => {
                    if !s.exists {
                        return Ok(String::new());
                    }
                    let status = s.status.unwrap_or(if s.running { "Running" } else { "Stopped" });
                    return Ok(
                        LIMA_LIST.replace("\"status\":\"Stopped\"", &format!("\"status\":\"{status}\""))
                    );
                }
                "create" => s.exists = true,
                "start" => s.running = true,
                "stop" => s.running = false,
                "delete" => {
                    s.exists = false;
                    s.running = false;
                }
                "shell" if line.contains("sudo cat") => return Ok(format!("{}\n", s.token)),
                "shell" if line.contains(crate::lima::DIAGNOSE_SCRIPT) => {
                    if !s.running {
                        return Err(propel_core::PropelError::Internal(format!(
                            "`limactl {line}` failed: instance is not running"
                        )));
                    }
                    return Ok(FakeLima::diagnosis(&s));
                }
                "shell" if line.contains(crate::lima::INSTALL_SCRIPT) => {
                    if let Some(b) = s.installs_build.clone() {
                        self.fake.state().build_id = Some(b);
                    }
                    // `systemctl reset-failed …; systemctl restart propel.service`.
                    if std::mem::take(&mut s.crashed) {
                        s.journal.clear();
                        drop(s);
                        self.serve();
                        return Ok(String::new());
                    }
                }
                _ => {}
            }
            let start = args[0] == "start" && s.dead_starts == 0 && !s.crashed;
            if args[0] == "start" {
                s.dead_starts = s.dead_starts.saturating_sub(1);
            }
            (start, matches!(args[0], "stop" | "delete"))
        };
        if start {
            self.serve();
        }
        if stop {
            self.halt();
        }
        Ok(String::new())
    }

    fn attach(&self, args: &[&str]) -> propel_core::Result<i32> {
        let mut s = self.st();
        s.calls.push(args.join(" "));
        Ok(s.attach_status)
    }
}

#[cfg(unix)]
/// A bridge to `lima`'s VM under `home`, for build `build`, polling fast.
pub fn bridge(home: &Path, lima: Arc<FakeLima>, build: &str) -> crate::lima::Bridge {
    let mut b = crate::lima::Bridge::new(home, lima.clone(), PAYLOAD, build);
    b.socket = lima.socket.clone();
    b.timing = crate::lima::Timing {
        poll: Duration::from_millis(5),
        probe: Duration::from_secs(5),
        ready: Duration::from_secs(5),
        diagnose: Duration::from_millis(500),
    };
    b
}

/// A non-stub payload.
pub const PAYLOAD: crate::lima::Payload = crate::lima::Payload {
    bytes: b"\x7fELF fake linux-aarch64 propel",
    sha256: Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
};

#[cfg(unix)]
/// The bridge socket under a temp `home`: `home/lima/propel-vm/sock/propel.sock`.
pub fn lima_socket(home: &Path) -> std::path::PathBuf {
    home.join("lima")
        .join(crate::lima::VM)
        .join("sock")
        .join("propel.sock")
}

/// A fixed loopback port that forwards each connection to whatever `target` names, or closes
/// it at once when that is `None`: a WSL distro's `127.0.0.1:7171`, up and down with its
/// daemon, at one address for the bridge (each fake daemon listens on a port of its own).
pub struct Relay {
    pub addr: SocketAddr,
    pub target: Arc<std::sync::Mutex<Option<SocketAddr>>>,
}

impl Relay {
    pub fn start() -> Relay {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let target: Arc<std::sync::Mutex<Option<SocketAddr>>> = Arc::default();
        let t = target.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(c) = c else { continue };
                let to = *t.lock().unwrap_or_else(|p| p.into_inner());
                let Some(to) = to else { continue };
                let Ok(up) = std::net::TcpStream::connect(to) else {
                    continue;
                };
                let (mut a, mut b) = (c.try_clone().unwrap(), up.try_clone().unwrap());
                let (mut c, mut up) = (c, up);
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut a, &mut b);
                    let _ = b.shutdown(std::net::Shutdown::Write);
                });
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut up, &mut c);
                    let _ = c.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        Relay { addr, target }
    }
}

/// The contents of a fake `wsl.exe`'s world: the `propel` distro.
#[derive(Debug)]
pub struct WslState {
    /// `wsl.exe` is missing (WSL isn't installed).
    pub missing: bool,
    /// What `wsl --version` prints (`None`: it fails, as the old inbox WSL does).
    pub version: Option<String>,
    pub exists: bool,
    pub running: bool,
    /// 1 or 2.
    pub wsl_version: u8,
    /// What `--list --verbose` reports instead of `Running`/`Stopped` (a localized state).
    pub state: Option<&'static str>,
    /// Another distro listed before `propel`.
    pub other: bool,
    /// `wsl.exe ARGS` per call, in order (`spawn ` before a detached one, `attach ` before a
    /// terminal one).
    pub calls: Vec<String>,
    /// What each `run` got on its stdin.
    pub input: Vec<Vec<u8>>,
    /// A call containing the key fails with the error.
    pub fail: Vec<(&'static str, propel_core::PropelError)>,
    /// `/etc/wsl.conf` in the distro.
    pub wsl_conf: String,
    /// `propel.service` is installed and enabled (the install script ran).
    pub installed: bool,
    /// The build id the daemon reports once the install script ran.
    pub installs_build: Option<String>,
    /// How many more holders leave the daemon down (a distro whose daemon doesn't answer).
    pub dead_starts: u32,
    /// What `attach` (`vm shell`) exits with.
    pub attach_status: i32,
    /// `propel.service` crash-looped into `start-limit-hit`: down until the install script
    /// resets it.
    pub crashed: bool,
    /// What `journalctl -u propel.service` shows.
    pub journal: Vec<String>,
}

impl Default for WslState {
    fn default() -> Self {
        WslState {
            missing: false,
            version: Some(WSL_VERSION.into()),
            exists: false,
            running: false,
            wsl_version: 2,
            state: None,
            other: false,
            calls: Vec::new(),
            input: Vec::new(),
            fail: Vec::new(),
            wsl_conf: String::new(),
            installed: false,
            installs_build: None,
            dead_starts: 0,
            attach_status: 0,
            crashed: false,
            journal: Vec::new(),
        }
    }
}

/// `wsl --version` on a current Windows 11.
pub const WSL_VERSION: &str = "WSL version: 2.3.26.0\nKernel version: 5.15.167.4-1\nWSLg version: 1.0.65\nMSRDC version: 1.2.5620\nDirect3D version: 1.611.1-81528511\nDXCore version: 10.0.26100.1-240331-1435.ge-release\nWindows version: 10.0.26100.2605\n";

/// The `/etc/wsl.conf` the pinned rootfs ships.
pub const ROOTFS_WSL_CONF: &str = "[boot]\nsystemd=true\n";

/// A scripted `wsl.exe` whose `propel` distro "runs" a fake daemon behind a [`Relay`]: a
/// holder (or a session that boots the distro, once installed) serves it, `--terminate` and
/// `--unregister` end it, the install script sets its build id. `--list --verbose` answers in
/// UTF-16LE, decoded as the real `wsl.exe`'s output is.
pub struct FakeWsl {
    pub state: std::sync::Mutex<WslState>,
    pub fake: Arc<FakeBackend>,
    pub relay: Relay,
    /// The distro's `/var/lib/propel/api-token` (kept across daemon restarts).
    pub token: std::path::PathBuf,
    /// Holds [`FakeWsl::token`].
    _dir: tempfile::TempDir,
    daemon: std::sync::Mutex<Option<Daemon>>,
}

impl std::fmt::Debug for FakeWsl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeWsl")
            .field("relay", &self.relay.addr)
            .finish_non_exhaustive()
    }
}

/// `text` as `wsl.exe` writes its own output without `WSL_UTF8`: UTF-16LE, `\r\n` lines.
pub fn utf16(text: &str) -> Vec<u8> {
    text.replace('\n', "\r\n")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect()
}

impl FakeWsl {
    pub fn new() -> Arc<FakeWsl> {
        let dir = tempfile::tempdir().unwrap();
        Arc::new(FakeWsl {
            state: std::sync::Mutex::new(WslState::default()),
            fake: FakeBackend::new(),
            relay: Relay::start(),
            token: dir.path().join("api-token"),
            _dir: dir,
            daemon: std::sync::Mutex::new(None),
        })
    }

    /// A distro that exists, is set up and runs this daemon (`build`).
    pub fn running(build: &str) -> Arc<FakeWsl> {
        let w = FakeWsl::new();
        w.fake.state().build_id = Some(build.into());
        {
            let mut s = w.st();
            s.exists = true;
            s.running = true;
            s.installed = true;
            s.wsl_conf = crate::wsl::WSL_CONF.into();
        }
        w.serve();
        w
    }

    pub fn st(&self) -> std::sync::MutexGuard<'_, WslState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn calls(&self) -> Vec<String> {
        self.st().calls.clone()
    }

    /// Calls that open a session in the distro (`-d propel …`, the holder included).
    pub fn sessions(&self) -> usize {
        self.calls().iter().filter(|c| c.contains("-d propel")).count()
    }

    pub fn serve(&self) {
        let mut d = self.daemon.lock().unwrap();
        if d.is_none() {
            let daemon = Daemon::start_with_token(&self.token, self.fake.clone());
            *self.relay.target.lock().unwrap() = Some(daemon.http);
            *d = Some(daemon);
        }
    }

    pub fn halt(&self) {
        *self.relay.target.lock().unwrap() = None;
        self.daemon.lock().unwrap().take();
    }

    /// The daemon's token, as the distro holds it.
    pub fn guest_token(&self) -> String {
        std::fs::read_to_string(&self.token).unwrap().trim().to_owned()
    }

    /// The daemon exits at start until systemd gives up on it ([`WslState::crashed`]).
    pub fn crash(&self, journal: &[&str]) {
        {
            let mut s = self.st();
            s.crashed = true;
            s.journal = journal.iter().map(|l| (*l).to_owned()).collect();
        }
        self.halt();
    }

    /// What [`crate::bridge::DIAGNOSE_SCRIPT`] prints in this distro (no socket unit runs:
    /// the daemon's TCP listener is the service's own).
    fn diagnosis(s: &WslState) -> String {
        let (svc, sock) = if s.crashed {
            (("failed", "start-limit-hit"), ("inactive", "success"))
        } else {
            (("activating", "success"), ("inactive", "success"))
        };
        let mut out = format!(
            "Id=propel.service\nActiveState={}\nResult={}\n\nId=propel.socket\nActiveState={}\nResult={}\n{}\n",
            svc.0,
            svc.1,
            sock.0,
            sock.1,
            crate::bridge::JOURNAL_MARK
        );
        for l in &s.journal {
            out.push_str(l);
            out.push('\n');
        }
        out
    }

    /// `wsl --list --verbose` as the real one prints it.
    fn list(s: &WslState) -> String {
        let mut t = "  NAME      STATE           VERSION\n".to_owned();
        if s.other {
            t.push_str("* Ubuntu    Stopped         2\n");
        }
        let state = s.state.unwrap_or(if s.running { "Running" } else { "Stopped" });
        t.push_str(&format!(
            "{} propel    {state:<15} {}\n",
            if s.other { " " } else { "*" },
            s.wsl_version
        ));
        t
    }

    /// The distro boots (a session or a holder): systemd starts the daemon if it is installed.
    fn boot(&self, s: &mut WslState) -> bool {
        let was = s.running;
        s.running = true;
        !was && s.installed && !s.crashed
    }
}

impl crate::wsl::Wslctl for FakeWsl {
    fn run(&self, args: &[&str], input: Option<&[u8]>) -> propel_core::Result<String> {
        use propel_core::PropelError;
        let line = args.join(" ");
        let mut s = self.st();
        s.calls.push(line.clone());
        s.input.push(input.unwrap_or_default().to_vec());
        if s.missing {
            return Err(crate::wsl::not_installed());
        }
        if let Some((_, e)) = s.fail.iter().find(|(k, _)| line.contains(k)) {
            return Err(e.clone());
        }
        let fail = |m: &str| {
            Err(PropelError::Internal(format!(
                "`wsl.exe {line}` failed (exit 1): {m}"
            )))
        };
        match args {
            ["--version"] => s
                .version
                .clone()
                .map_or_else(|| fail("Invalid command line option: --version"), Ok),
            ["--list", "--verbose"] if !s.exists && !s.other => {
                fail("Windows Subsystem for Linux has no installed distributions.")
            }
            ["--list", "--verbose"] if !s.exists => Ok(propel_core::windows::decode_output(&utf16(
                "  NAME      STATE           VERSION\n* Ubuntu    Stopped         2\n",
            ))),
            ["--list", "--verbose"] => Ok(propel_core::windows::decode_output(&utf16(&FakeWsl::list(&s)))),
            ["--list", "--running", "--quiet"] => Ok(if s.running {
                "propel\n".into()
            } else {
                String::new()
            }),
            ["--import", "propel", _dir, _rootfs, "--version", "2"] => {
                s.exists = true;
                s.running = false;
                s.wsl_conf = ROOTFS_WSL_CONF.into();
                Ok(String::new())
            }
            ["--terminate", "propel"] | ["--unregister", "propel"] => {
                s.running = false;
                if args[0] == "--unregister" {
                    s.exists = false;
                    s.installed = false;
                }
                drop(s);
                self.halt();
                Ok(String::new())
            }
            [
                "-d",
                "propel",
                "-u",
                "root",
                "--cd",
                "/",
                "--exec",
                "sh",
                "-c",
                script,
            ] if s.exists => {
                let script = *script;
                let start = self.boot(&mut s);
                let out = if script == crate::wsl::INSTALL_SCRIPT {
                    s.installed = true;
                    if let Some(b) = s.installs_build.clone() {
                        self.fake.state().build_id = Some(b);
                    }
                    s.crashed = false;
                    s.journal.clear();
                    // `systemctl restart propel.service`.
                    drop(s);
                    self.halt();
                    self.serve();
                    return Ok(String::new());
                } else if script == crate::wsl::wsl_conf_script() {
                    if s.wsl_conf == crate::wsl::WSL_CONF {
                        String::new()
                    } else {
                        s.wsl_conf = crate::wsl::WSL_CONF.into();
                        "changed\n".into()
                    }
                } else if script == format!("cat {}", crate::bridge::GUEST_TOKEN) {
                    match std::fs::read_to_string(&self.token) {
                        Ok(t) => t,
                        Err(_) => return fail("cat: /var/lib/propel/api-token: No such file or directory"),
                    }
                } else if script == crate::bridge::DIAGNOSE_SCRIPT {
                    FakeWsl::diagnosis(&s)
                } else {
                    String::new()
                };
                drop(s);
                if start {
                    self.serve();
                }
                Ok(out)
            }
            ["-d", "propel", ..] => fail("There is no distribution with the supplied name."),
            _ => fail("unscripted call"),
        }
    }

    fn attach(&self, args: &[&str]) -> propel_core::Result<i32> {
        let mut s = self.st();
        s.calls.push(format!("attach {}", args.join(" ")));
        s.input.push(Vec::new());
        Ok(s.attach_status)
    }

    fn spawn(&self, args: &[&str]) -> propel_core::Result<()> {
        let mut s = self.st();
        s.calls.push(format!("spawn {}", args.join(" ")));
        s.input.push(Vec::new());
        if !s.exists {
            return Ok(());
        }
        s.running = true;
        let up = s.installed && !s.crashed && s.dead_starts == 0;
        s.dead_starts = s.dead_starts.saturating_sub(1);
        drop(s);
        if up {
            self.serve();
        }
        Ok(())
    }
}

/// A transport serving `body` at any URL (a rootfs), counting its requests.
#[derive(Debug, Default)]
pub struct RootfsServer {
    pub body: Vec<u8>,
    pub gets: std::sync::atomic::AtomicUsize,
}

impl propel_core::assets::download::Transport for RootfsServer {
    fn get(
        &self,
        _url: &str,
        _headers: &[(&str, &str)],
    ) -> std::io::Result<propel_core::assets::download::HttpResponse> {
        self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(propel_core::assets::download::HttpResponse {
            status: 200,
            headers: vec![("content-length".into(), self.body.len().to_string())],
            body: Box::new(std::io::Cursor::new(self.body.clone())),
        })
    }
}

/// A WSL bridge to `wsl`'s distro under `home`, for build `build`, polling fast.
pub fn wsl_bridge(home: &Path, wsl: Arc<FakeWsl>, build: &str) -> crate::wsl::WslBridge {
    let mut b = crate::wsl::WslBridge::new(
        home,
        wsl.clone(),
        Arc::new(RootfsServer::default()),
        PAYLOAD,
        build,
    );
    b.api = wsl.relay.addr.to_string();
    b.timing = crate::bridge::Timing {
        poll: Duration::from_millis(5),
        probe: Duration::from_secs(5),
        ready: Duration::from_secs(5),
        diagnose: Duration::from_millis(500),
    };
    b
}

/// Writes an executable script from a child process: written here, its open write fd would be
/// inherited by whatever another test thread forks meanwhile, and starting the script before
/// that child execs fails with ETXTBSY ("Text file busy").
#[cfg(unix)]
pub(crate) fn write_exe(path: &std::path::Path, body: &str) {
    use std::io::Write as _;
    let mut c = std::process::Command::new("sh")
        .args([
            "-c",
            "cat > \"$1.tmp\" && chmod 755 \"$1.tmp\" && mv \"$1.tmp\" \"$1\"",
            "sh",
        ])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
    assert!(c.wait().unwrap().success());
}

/// Leaves a socket file at `path` that nothing listens on: connections are refused. A child
/// another test thread forked meanwhile holds a copy of the listener until its `exec`, and a
/// connection made until then is accepted, then closed unanswered; so this waits for the refusal.
#[cfg(unix)]
pub(crate) fn stale_socket(path: &Path) {
    use std::os::unix::net::{UnixListener, UnixStream};
    drop(UnixListener::bind(path).unwrap());
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(path).is_ok() {
        assert!(
            std::time::Instant::now() < end,
            "{} still listens",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A systemd whose `propel.service` is in `state` (`ActiveState`; `None`: `systemctl` can't be
/// asked), recording every command (the Linux tests').
#[cfg(unix)]
#[derive(Clone)]
pub struct Systemd {
    state: Option<&'static str>,
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

#[cfg(unix)]
impl Systemd {
    pub fn new(state: Option<&'static str>) -> Systemd {
        Systemd {
            state,
            log: Arc::default(),
        }
    }

    /// Every command run, in order.
    pub fn lines(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

/// `systemctl show -p ActiveState --value propel.service`: how [`Systemd`]'s state is asked.
#[cfg(unix)]
pub const SHOW: &str = "systemctl show -p ActiveState --value propel.service";

#[cfg(unix)]
impl propel_core::setup::Runner for Systemd {
    fn run(&self, argv: &[&str]) -> propel_core::Result<()> {
        self.log.lock().unwrap().push(argv.join(" "));
        Ok(())
    }

    fn output(&self, argv: &[&str]) -> propel_core::Result<String> {
        self.run(argv)?;
        self.state
            .map(|s| format!("{s}\n"))
            .ok_or_else(|| propel_core::PropelError::Internal("`systemctl` is not installed".into()))
    }
}

/// Installs three small files (runsc and the rootfs for gVisor) and reports four downloads.
#[derive(Clone, Debug, Default)]
pub struct FakeProvider(pub Arc<AtomicUsize>);
impl AssetProvider for FakeProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::LocalBuild
    }
    fn ensure(
        &self,
        plan: &AssetPlan,
        store: &AssetStore,
        p: &dyn Progress,
    ) -> Result<(RuntimeAssets, DownloadStats)> {
        self.0.fetch_add(1, Ordering::SeqCst);
        p.step("Downloading the fakes");
        let put = |path: std::path::PathBuf, body: &[u8]| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            InstalledFile::record(&path)
        };
        let hash = plan.assets_hash();
        let runtime = RuntimeAssets {
            assets_hash: hash,
            // A gVisor plan: runsc instead of Firecracker and its kernel.
            firecracker: match plan.backend {
                propel_proto::api::BackendId::Firecracker => Some(put(
                    store.firecracker(&plan.firecracker_version, plan.arch),
                    b"fc",
                )?),
                _ => None,
            },
            kernel: match plan.gvisor {
                None => Some(put(store.kernel(&plan.kernel_version, plan.arch), b"kernel")?),
                Some(_) => None,
            },
            runsc: match plan.gvisor {
                Some(_) => Some(put(store.runsc("1", plan.arch), b"runsc")?),
                None => None,
            },
            e2fsprogs: match &plan.e2fsprogs {
                Some(pin) => Some(propel_core::assets::installed::InstalledE2fsprogs {
                    version: pin.version.clone(),
                    sha256: pin.sha256,
                    programs: vec![put(store.e2fsprogs(pin).join("mke2fs"), b"mke2fs")?],
                    missing: None,
                }),
                None => None,
            },
            rootfs: put(store.rootfs(&hash), b"rootfs")?,
        };
        propel_core::assets::installed::InstalledAssets::new(plan, self.kind(), &runtime).write(store)?;
        Ok((
            runtime,
            DownloadStats {
                downloads: 4,
                bytes: 3 << 20,
                cached: 0,
            },
        ))
    }
}

/// A guest side that isn't the stub a dev build embeds.
pub fn payload() -> Result<GuestPayload> {
    Ok(GuestPayload {
        guest_init: b"\x7fELF init".to_vec(),
        agent_jar: b"PK jar".to_vec(),
        flush_jar: b"PK flush".to_vec(),
        renew_jar: b"PK renew".to_vec(),
        load_jar: b"PK load".to_vec(),
    })
}
