//! The `propel-engine` command tree (spec §5.1; the binary was `propel` before the platform
//! split, which left module dispatch to the front door `propel`).

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use propel_core::duration::{HumanDuration, SignedDuration};
use propel_core::net::slots::MAX_SLOTS;
use propel_core::recipe::{DEFAULT_MEMORY_MIB, DEFAULT_VCPUS, PORTS_PER_SLOT};
use propel_proto::api::{
    DEFAULT_EXEC_IDLE_MS, DEFAULT_EXEC_TIMEOUT_MS, DEFAULT_HIBERNATE_TIMEOUT_MS, DEFAULT_READY_TIMEOUT_MS,
    DEFAULT_SPAWN_COUNT, MAX_SPAWN_COUNT,
};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "propel-engine",
    bin_name = "propel-engine",
    version,
    about = "Instant, disposable Minecraft servers restored from microVM snapshots",
    propagate_version = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Debug, Args)]
pub struct Global {
    /// Machine-readable output on stdout (progress and logs go to stderr).
    #[arg(long, global = true)]
    pub json: bool,
    /// Daemon address: `unix:PATH` or `http://ADDR`.
    #[arg(long, global = true, env = "PROPEL_HOST", value_parser = parse_host)]
    pub host: Option<Host>,
    /// Only print results and errors.
    #[arg(long, short = 'q', global = true, conflicts_with = "verbose")]
    pub quiet: bool,
    /// More detail (repeatable).
    #[arg(short = 'v', long, global = true, action = ArgAction::Count)]
    pub verbose: u8,
}

/// Where the daemon listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    Unix(PathBuf),
    Http(String),
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Host::Unix(p) => write!(f, "unix:{}", p.display()),
            Host::Http(a) => write!(f, "http://{a}"),
        }
    }
}

pub fn parse_host(s: &str) -> Result<Host, String> {
    if let Some(p) = s.strip_prefix("unix:") {
        if p.is_empty() {
            return Err("unix: needs a socket path".into());
        }
        return Ok(Host::Unix(PathBuf::from(p)));
    }
    if let Some(a) = s.strip_prefix("http://") {
        let a = a.trim_end_matches('/');
        let ok = match a.rsplit_once(':') {
            Some((h, port)) => !h.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0),
            None => false,
        };
        if !ok {
            return Err(format!("{s:?}: expected http://HOST:PORT"));
        }
        return Ok(Host::Http(a.to_owned()));
    }
    Err(format!("{s:?}: expected unix:PATH or http://HOST:PORT"))
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Install what Propel runs servers with: the runtime assets and, on Linux, the daemon's units;
    /// on Windows the WSL2 distro that holds both.
    Setup(SetupArgs),
    /// Scaffold a starter propel.toml.
    Init(InitArgs),
    /// Probe this host: KVM, nesting, hugepages, userfaultfd, memory backing.
    Doctor(DoctorArgs),
    /// Resolve a recipe, bake the server image (cached) and take a snapshot.
    Build(BuildArgs),
    /// Restore instance(s) from a snapshot.
    Spawn(SpawnArgs),
    /// Kill an instance and restore a fresh one in the same slot and port.
    Reset(ResetArgs),
    /// Snapshot a running instance where it stands; players stay connected, and a later
    /// `reset` rolls back to this point.
    #[command(visible_alias = "checkpoint")]
    Snap(SnapArgs),
    /// What an instance's guest serves on its metadata service (127.0.0.1:7172).
    #[command(subcommand)]
    Metadata(MetadataCmd),
    /// List instances.
    Ls(LsArgs),
    /// Run a console line (or, with --shell, a debug guest command).
    Exec(ExecArgs),
    /// Show an instance's Paper log.
    Logs(LogsArgs),
    /// Real Server List Ping: handshake → status → ping/pong.
    Ping(PingArgs),
    /// Stop instance(s) and release everything they hold (a volume stays).
    Kill(KillArgs),
    /// Save a volume-backed instance's world and memory, then stop its VM (`wake` resumes it).
    #[command(visible_alias = "sleep")]
    Hibernate(HibernateArgs),
    /// Bring an asleep (or stopped) volume-backed instance back.
    Wake(WakeArgs),
    /// Snapshot lifecycle.
    #[command(subcommand)]
    Snapshots(SnapshotsCmd),
    /// Persistent worlds: disks that outlive every instance mounted on them.
    #[command(subcommand)]
    Volumes(VolumesCmd),
    /// One-way network groups: a proxy instance reaches backend instances' game port.
    #[command(subcommand, visible_alias = "networks")]
    Network(NetworkCmd),
    /// Run the daemon.
    Serve(ServeArgs),
    /// Manage the WSL2 distro the daemon runs in on Windows, `propel`.
    #[command(subcommand)]
    Vm(VmCmd),
    /// Where clients reach the daemon (endpoint, token file, features), starting it unless
    /// --no-start.
    Connect(ConnectArgs),
    /// Remove what `setup` installed. The daemon's data (on Windows, the WSL2 distro that holds it)
    /// goes only with --purge.
    Uninstall(UninstallArgs),
    /// Print version, build id and embedded artefact digests.
    Version,
    /// Developer tools: cold-boot a server, step its clock, talk to its guest (hidden).
    #[command(subcommand, hide = true)]
    Debug(DebugCmd),
}

impl Cmd {
    #[cfg(test)]
    pub fn name(&self) -> &'static str {
        match self {
            Cmd::Setup(_) => "setup",
            Cmd::Init(_) => "init",
            Cmd::Doctor(_) => "doctor",
            Cmd::Build(_) => "build",
            Cmd::Spawn(_) => "spawn",
            Cmd::Reset(_) => "reset",
            Cmd::Snap(_) => "snap",
            Cmd::Metadata(_) => "metadata",
            Cmd::Ls(_) => "ls",
            Cmd::Exec(_) => "exec",
            Cmd::Logs(_) => "logs",
            Cmd::Ping(_) => "ping",
            Cmd::Kill(_) => "kill",
            Cmd::Hibernate(_) => "hibernate",
            Cmd::Wake(_) => "wake",
            Cmd::Snapshots(_) => "snapshots",
            Cmd::Volumes(_) => "volumes",
            Cmd::Network(_) => "network",
            Cmd::Serve(_) => "serve",
            Cmd::Vm(_) => "vm",
            Cmd::Connect(_) => "connect",
            Cmd::Uninstall(_) => "uninstall",
            Cmd::Version => "version",
            Cmd::Debug(_) => "debug",
        }
    }
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    /// CI mode: install the kvm udev rule, no prompts.
    #[arg(long)]
    pub ci: bool,
    /// Use this assets lock instead of the embedded one.
    #[arg(long, value_name = "PATH")]
    pub assets_lock: Option<PathBuf>,
    /// Reinstall even if assets verify.
    #[arg(long)]
    pub force: bool,
    /// Which runtime to install: `auto` is Firecracker where KVM works, else gVisor; on a Mac, `hvf`.
    #[arg(long, value_enum, default_value_t = BackendArg::Auto, env = "PROPEL_BACKEND")]
    pub backend: BackendArg,
}

#[derive(Debug, Args)]
pub struct ConnectArgs {
    /// Report a daemon that is stopped (on Windows, a sleeping distro) as not running instead of
    /// starting it.
    #[arg(long)]
    pub no_start: bool,
}

#[derive(Debug, Args)]
pub struct UninstallArgs {
    /// Uninstall even while the daemon is busy (instances, builds, background jobs end) or
    /// can't be asked whether it is.
    #[arg(long)]
    pub force: bool,
    /// Also delete the daemon's data (snapshots, images, volumes): on Linux /var/lib/propel and
    /// /run/propel; on macOS what is under ~/.propel; on Windows the WSL2 distro, which holds it
    /// (refused without --purge), and the rootfs download.
    #[arg(long)]
    pub purge: bool,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Which backend to check: `auto` is Firecracker where KVM works, else gVisor (pass the
    /// one `propel-engine setup --backend` installed); on a Mac, `hvf`.
    #[arg(long, value_enum, default_value_t = BackendArg::Auto, env = "PROPEL_BACKEND")]
    pub backend: BackendArg,
}

/// `--backend`: what runs instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    /// Firecracker where KVM works, else gVisor (when installed).
    Auto,
    /// Firecracker microVMs (KVM required).
    Firecracker,
    /// gVisor sandboxes (`runsc`, no KVM needed; no page sharing).
    Gvisor,
    /// Propel's own microVMs on macOS (Hypervisor.framework; no root).
    Hvf,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Directory to scaffold (created if missing).
    #[arg(default_value = ".")]
    pub dir: PathBuf,
    /// Paper version.
    #[arg(long, value_name = "VERSION", default_value = propel_core::scaffold::DEFAULT_PAPER_VERSION)]
    pub paper: String,
    /// Snapshot name (default: derived from the directory name).
    #[arg(long)]
    pub name: Option<String>,
    /// Accept the Minecraft EULA (https://aka.ms/MinecraftEULA) in the generated recipe.
    #[arg(long)]
    pub accept_eula: bool,
    /// Overwrite an existing propel.toml.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StoreArg {
    Disk,
    Memory,
}

#[derive(Debug, Args)]
pub struct BuildArgs {
    /// Recipe file or directory containing propel.toml (default: ./propel.toml).
    #[arg(value_name = "RECIPE")]
    pub recipe: Option<PathBuf>,
    /// The recipe, as a flag (same as the positional argument).
    #[arg(long = "recipe", value_name = "PATH", conflicts_with = "recipe")]
    pub recipe_flag: Option<PathBuf>,
    /// Snapshot name (default: the recipe's `name`, else the recipe directory's name).
    #[arg(long)]
    pub name: Option<String>,
    /// Fail if resolution would change propel.lock.
    #[arg(long)]
    pub locked: bool,
    /// Rebuild even if an identical eligible snapshot exists.
    #[arg(long)]
    pub force: bool,
    /// `disk` also writes the compressed disk tier, which survives a reboot.
    #[arg(long, value_enum, default_value_t = StoreArg::Disk)]
    pub store: StoreArg,
    /// Overrides the recipe's `snapshot.max_age`.
    #[arg(long, value_name = "DUR")]
    pub max_age: Option<HumanDuration>,
    /// Queue for room to boot the build's VMs instead of failing with exit 7.
    #[arg(long, value_name = "DUR")]
    pub wait_capacity: Option<HumanDuration>,
    /// Fail as soon as the snapshot's server logs a line this matches before it is ready (a
    /// regex on the ANSI-stripped line; repeatable).
    #[arg(long, value_name = "REGEX")]
    pub fail_on_log: Vec<String>,
    /// Start the server with all its plugins, even if only some changed (the recipe's
    /// `snapshot.layers = false`).
    #[arg(long)]
    pub no_layers: bool,
}

impl BuildArgs {
    pub fn recipe_arg(&self) -> PathBuf {
        self.recipe
            .clone()
            .or_else(|| self.recipe_flag.clone())
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

const READY_TIMEOUT: HumanDuration = HumanDuration::from_millis(DEFAULT_READY_TIMEOUT_MS);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WaitArg {
    Ready,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ClockFromArg {
    Host,
    Snapshot,
}

#[derive(Debug, Args)]
pub struct SpawnArgs {
    /// Snapshot id, unique id prefix, or name (default: the snapshot of ./propel.toml, else the
    /// only snapshot there is).
    pub snapshot: Option<String>,
    /// Instance name (default: `<snapshot>-<n>`, the lowest free n).
    #[arg(long)]
    pub name: Option<String>,
    #[arg(
        long,
        default_value_t = DEFAULT_SPAWN_COUNT,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_SPAWN_COUNT))
    )]
    pub count: u32,
    /// Guest wall clock offset at restore, e.g. +24h or -1h.
    #[arg(long, value_name = "DUR", allow_hyphen_values = true)]
    pub clock_offset: Option<SignedDuration>,
    /// Where the guest's wall clock goes on from: now, or the moment the snapshot was taken (also
    /// after a reset). Snapshot goes with neither --clock-offset nor --volume.
    #[arg(long, value_enum, default_value_t = ClockFromArg::Host)]
    pub clock_from: ClockFromArg,
    #[arg(long, value_enum, default_value_t = WaitArg::Ready)]
    pub wait: WaitArg,
    #[arg(long, value_name = "DUR", default_value_t = READY_TIMEOUT)]
    pub timeout: HumanDuration,
    /// Queue for capacity instead of failing with exit 7.
    #[arg(long, value_name = "DUR")]
    pub wait_capacity: Option<HumanDuration>,
    /// Rebuild a stale snapshot from its recipe and spawn from the result.
    #[arg(long)]
    pub rebuild_stale: bool,
    /// Kill a running instance with the same name first.
    #[arg(long)]
    pub replace: bool,
    /// Don't inject host entropy with the clock step, nor renew the JVM's random generators
    /// (clones then share the snapshot's random numbers; for tests).
    #[arg(long)]
    pub no_inject_entropy: bool,
    /// Mount a persistent volume (name or id) as the server dir: an existing one is re-attached,
    /// a new name is created from the snapshot's world first.
    #[arg(long, value_name = "NAME|ID", conflicts_with = "count")]
    pub volume: Option<String>,
    /// Don't keep the game port answering while the volume's instance is asleep (by default a
    /// sleeping instance answers status pings and a join wakes it).
    #[arg(long, requires = "volume")]
    pub no_wake_on_join: bool,
    /// Only these players' joins wake it (a file with one name per line; `#` comments).
    #[arg(
        long,
        value_name = "FILE",
        requires = "volume",
        conflicts_with = "no_wake_on_join"
    )]
    pub known_players: Option<std::path::PathBuf>,
    /// How long a join that wakes it is held before it is told to reconnect [default: 25s].
    #[arg(
        long,
        value_name = "DUR",
        requires = "volume",
        conflicts_with = "no_wake_on_join"
    )]
    pub wake_hold: Option<HumanDuration>,
    /// What the guest's metadata service serves: inline JSON, or `@FILE` (at most 64 KiB).
    #[arg(long, value_name = "JSON|@FILE")]
    pub metadata: Option<String>,
    /// Whose the instances are: a tag `ls --json` shows, for a tool to find its own.
    #[arg(long, value_name = "TAG")]
    pub owner: Option<String>,
}

/// What followed `snap --fork`: a count, or (a bare `--fork` before the instance) its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkArg {
    Count(u32),
    Instance(String),
}

fn parse_fork(s: &str) -> Result<ForkArg, String> {
    match s.parse::<u32>() {
        Ok(n) if n <= MAX_SPAWN_COUNT => Ok(ForkArg::Count(n)),
        Ok(n) => Err(format!("{n} is not in 0..={MAX_SPAWN_COUNT}")),
        Err(_) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            Err(format!("{s} is not in 0..={MAX_SPAWN_COUNT}"))
        }
        Err(_) => Ok(ForkArg::Instance(s.to_owned())),
    }
}

impl SnapArgs {
    /// `(forks, instance)`: `snap --fork web` is one fork of `web`, as `snap web --fork` is.
    pub fn forks_of(&self) -> Result<(u32, Option<&str>), propel_core::PropelError> {
        match (&self.fork, self.instance.as_deref()) {
            (None, i) => Ok((0, i)),
            (Some(ForkArg::Count(n)), i) => Ok((*n, i)),
            (Some(ForkArg::Instance(w)), None) => Ok((1, Some(w))),
            (Some(ForkArg::Instance(w)), Some(i)) => Err(propel_core::PropelError::InvalidArgument(format!(
                "--fork takes a count, not {w:?} (the instance is {i:?}): `propel-engine snap {i} --fork N`"
            ))),
        }
    }
}

#[derive(Debug, Args)]
pub struct SnapArgs {
    /// Instance id/name (default: the only running instance).
    pub instance: Option<String>,
    /// The new snapshot's name (default: `<snapshot>-snap-<n>`, the lowest free n).
    #[arg(long)]
    pub name: Option<String>,
    /// Also restore N more instances from the new snapshot (`--fork` alone: one).
    #[arg(
        long,
        value_name = "N",
        num_args = 0..=1,
        default_missing_value = "1",
        value_parser = parse_fork
    )]
    pub fork: Option<ForkArg>,
    /// How long the instance that carries on (and each fork) may take to be ready.
    #[arg(long, value_name = "DUR", default_value_t = READY_TIMEOUT)]
    pub timeout: HumanDuration,
    /// Run a full GC and drop caches in the guest first (before anyone is drained): may shrink
    /// the disk tier; adds 1–2 s to the request, never to the blink.
    #[arg(long)]
    pub prep: bool,
}

#[derive(Debug, Subcommand)]
pub enum MetadataCmd {
    /// Replace what a ready instance's guest serves; long polls in the guest wake at once.
    Set {
        /// `[INSTANCE] JSON|@FILE` (default instance: the only running one).
        #[arg(
            required = true,
            num_args = 1..=2,
            value_names = ["INSTANCE", "JSON|@FILE"]
        )]
        args: Vec<String>,
    },
}

#[derive(Debug, Args)]
pub struct HibernateArgs {
    /// Instance id/name (default: the only running instance).
    pub instance: Option<String>,
    /// Kick connected players instead of refusing.
    #[arg(long)]
    pub kick: bool,
    /// Also upload the hibernate snapshot to the daemon's object store (in the background,
    /// retried; the local tiers stay authoritative meanwhile).
    #[arg(long)]
    pub push: bool,
    #[arg(long, value_name = "DUR", default_value_t = HumanDuration::from_millis(DEFAULT_HIBERNATE_TIMEOUT_MS))]
    pub timeout: HumanDuration,
}

#[derive(Debug, Args)]
pub struct WakeArgs {
    /// Instance id/name (default: the only asleep or stopped instance).
    pub instance: Option<String>,
    /// Guest wall clock offset once awake, e.g. +7d.
    #[arg(long, value_name = "DUR", allow_hyphen_values = true)]
    pub clock_offset: Option<SignedDuration>,
    #[arg(long, value_name = "DUR", default_value_t = READY_TIMEOUT)]
    pub timeout: HumanDuration,
}

#[derive(Debug, Subcommand)]
pub enum VolumesCmd {
    /// List volumes, their generation and the instance each is attached to.
    Ls,
    /// Create a volume from a snapshot's world (`spawn --volume NEW` does this too).
    Create {
        /// Snapshot id, unique id prefix, or name.
        snapshot: String,
        #[arg(long)]
        name: Option<String>,
        /// Disk size in GiB (`8` or `8GiB`), at least the world's.
        #[arg(long, value_name = "GiB", value_parser = parse_gib)]
        size: Option<u32>,
    },
    /// Show one volume (id, unique id prefix, or name).
    Inspect { volume: String },
    /// Delete a volume and its world. The only way a world is deleted.
    Rm {
        volume: String,
        /// Also kill (or forget) the instance attached to it.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum NetworkCmd {
    /// Let a proxy instance open connections to backend instances' game port, each at a stable
    /// address in the proxy (`172.16.1.<k>:25565`, in `--backend` order).
    Create {
        name: String,
        /// A proxy instance (id, unique id prefix, or name); repeatable.
        #[arg(long, value_name = "INSTANCE", required = true)]
        proxy: Vec<String>,
        /// A backend: its service name and instance (`lobby=lobby-1`); repeatable.
        #[arg(long, value_name = "SERVICE=INSTANCE", required = true, value_parser = parse_backend)]
        backend: Vec<(String, String)>,
    },
    /// List network groups and their members.
    Ls,
    /// Show one network group (id, unique id prefix, or name).
    Inspect { network: String },
    /// Remove a network group: its links come down, its members keep running.
    Rm { network: String },
}

fn parse_backend(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((svc, ins)) if !svc.is_empty() && !ins.is_empty() => Ok((svc.to_owned(), ins.to_owned())),
        _ => Err(format!("{s:?}: expected SERVICE=INSTANCE, like lobby=lobby-1")),
    }
}

/// A volume's size in GiB: `11`, `11G`, `11GiB` (any case).
fn parse_gib(s: &str) -> Result<u32, String> {
    let lower = s.trim().to_ascii_lowercase();
    let digits = lower
        .strip_suffix("gib")
        .or_else(|| lower.strip_suffix('g'))
        .unwrap_or(&lower);
    match digits.parse::<u32>() {
        Ok(n) if (1..=1024).contains(&n) => Ok(n),
        Ok(_) => Err(format!("{s:?}: must be 1–1024 GiB")),
        Err(_) => Err(format!("{s:?}: expected GiB, e.g. 11 or 11GiB")),
    }
}

#[derive(Debug, Args)]
pub struct ResetArgs {
    /// Instance id/name (default: the only running instance).
    pub instance: Option<String>,
    /// Start this snapshot (id or name) in its place, at the same address, instead of its own.
    #[arg(long, value_name = "SNAPSHOT")]
    pub snapshot: Option<String>,
    #[arg(long, value_name = "DUR", default_value_t = READY_TIMEOUT)]
    pub timeout: HumanDuration,
    /// How long to wait for room, while the old server runs on (default: as long as --timeout; 0s: not at
    /// all, exit 7).
    #[arg(long, value_name = "DUR")]
    pub wait_capacity: Option<HumanDuration>,
}

#[derive(Debug, Args)]
pub struct LsArgs {
    /// Include exited instances.
    #[arg(long)]
    pub all: bool,
    #[arg(long)]
    pub snapshot: Option<String>,
}

/// How `exec` and `debug exec` run a line or command in the guest (everything but the line).
#[derive(Debug, Args)]
pub struct ExecFlags {
    /// Return once a logged line matches this regex (ANSI stripped).
    #[arg(long, conflicts_with = "shell")]
    pub expect: Option<String>,
    /// Without --expect: return once nothing was logged for this long. The first line gets longer
    /// (2 s, at most the timeout).
    #[arg(long, value_name = "DUR", default_value_t = HumanDuration::from_millis(DEFAULT_EXEC_IDLE_MS), conflicts_with = "shell")]
    pub idle: HumanDuration,
    /// Give up after this long.
    #[arg(long, value_name = "DUR", default_value_t = HumanDuration::from_millis(DEFAULT_EXEC_TIMEOUT_MS))]
    pub timeout: HumanDuration,
    /// Run a guest command instead (`-- ARGV…`; needs a debug_exec launch config).
    #[arg(long, requires = "argv")]
    pub shell: bool,
    #[arg(last = true, requires = "shell", value_name = "ARGV")]
    pub argv: Vec<String>,
}

/// What `debug exec` runs in the guest.
#[derive(Debug, Args)]
pub struct ExecOpts {
    /// Console line.
    #[arg(required_unless_present = "shell", conflicts_with = "shell")]
    pub line: Option<String>,
    #[command(flatten)]
    pub flags: ExecFlags,
}

/// `exec [INSTANCE] LINE` or `exec [INSTANCE] --shell -- ARGV…`: the instance defaults to the only
/// running one.
#[derive(Debug, Args)]
pub struct ExecArgs {
    /// `[INSTANCE] LINE` (quote a line with spaces), or `[INSTANCE]` with --shell.
    #[arg(value_name = "INSTANCE] [LINE", num_args = 0..=2)]
    pub words: Vec<String>,
    #[command(flatten)]
    pub flags: ExecFlags,
}

impl ExecArgs {
    /// The instance (`None`: the only running one) and the console line (`None` with --shell).
    pub fn target(&self) -> Result<(Option<&str>, Option<&str>), String> {
        let w: Vec<&str> = self.words.iter().map(String::as_str).collect();
        match (self.flags.shell, w.as_slice()) {
            (true, []) => Ok((None, None)),
            (true, [i]) => Ok((Some(i), None)),
            (true, _) => Err(format!(
                "--shell takes at most an INSTANCE before `--`, not {:?}",
                self.words
            )),
            (false, []) => Err(
                "a console line is required: `propel-engine exec [INSTANCE] LINE` (or --shell -- ARGV…)"
                    .into(),
            ),
            (false, [line]) => Ok((None, Some(line))),
            (false, [i, line]) => Ok((Some(i), Some(line))),
            (false, _) => Err(format!(
                "expected `[INSTANCE] LINE`, got {} words (quote a line with spaces)",
                w.len()
            )),
        }
    }
}

#[derive(Debug, Args)]
pub struct LogsArgs {
    /// Instance id/name (default: the only running instance).
    pub instance: Option<String>,
    #[arg(short = 'f', long)]
    pub follow: bool,
    #[arg(long, value_name = "OFFSET")]
    pub from: Option<u64>,
    /// Every line as logged (by default an offline server's Mojang-discovery retry traces are
    /// hidden; -v shows them too).
    #[arg(long)]
    pub raw: bool,
}

#[derive(Debug, Args)]
pub struct PingArgs {
    /// Instance id/name, or HOST:PORT (default: the only running instance).
    pub target: Option<String>,
    #[arg(long, value_name = "DUR", default_value = "5s")]
    pub timeout: HumanDuration,
}

#[derive(Debug, Subcommand)]
pub enum DebugCmd {
    /// Cold-boot a server directory (or a built server image) in a microVM and hold it until
    /// SIGINT/SIGTERM. Linux, root.
    Boot(DebugBootArgs),
    /// Step the guest's wall clock over vsock 53 (the restore STEP).
    Step(DebugStepArgs),
    /// Run a console line (or, with --shell, a guest command) over the control channel.
    Exec(DebugExecArgs),
    /// Print the guest's Paper log.
    Logs(DebugLogsArgs),
    /// Send one raw control request (`{"op":"health"}`) and print the reply.
    Control(DebugControlArgs),
    /// Compress a memory file into `propel.chunks/v1` (4 threads): the daemon's disk-tier
    /// helper, which it runs in its idle cgroup.
    Compress(DebugCompressArgs),
}

#[derive(Debug, Args)]
pub struct DebugCompressArgs {
    /// The memory file (a hot tier).
    #[arg(long, value_name = "PATH")]
    pub src: PathBuf,
    /// Where the chunks go (created).
    #[arg(long, value_name = "PATH")]
    pub out: PathBuf,
    /// Where their index's JSON goes.
    #[arg(long, value_name = "PATH")]
    pub index: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EgressArg {
    None,
    Nat,
}

#[derive(Debug, Args)]
pub struct DebugBootArgs {
    /// A server directory (paper.jar, eula.txt, plugins/…) or an ext4 server image.
    pub server: PathBuf,
    /// Bake: boot the drive read-write, wait for `Done (`, shut down cleanly and fsck.
    #[arg(long)]
    pub bake: bool,
    /// Where the server image built from a directory goes (kept). Default: the instance dir.
    #[arg(long, value_name = "PATH")]
    pub image: Option<PathBuf>,
    /// Guest egress of a server directory (recorded in the image built from it; default none).
    /// A bake itself always has egress; an image carries its own.
    #[arg(long, value_enum)]
    pub egress: Option<EgressArg>,
    /// Nameservers when --egress nat (default 1.1.1.1).
    #[arg(long, value_name = "IP", value_delimiter = ',')]
    pub dns: Vec<std::net::Ipv4Addr>,
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u16).range(0..i64::from(MAX_SLOTS)))]
    pub slot: u16,
    /// Extra guest ports, forwarded from host ports `25600 + 20·slot + 1…`.
    #[arg(long = "port", value_name = "GUEST_PORT")]
    pub ports: Vec<u16>,
    #[arg(long, value_name = "MiB", default_value_t = DEFAULT_MEMORY_MIB)]
    pub memory_mib: u32,
    #[arg(long, default_value_t = DEFAULT_VCPUS)]
    pub vcpus: u32,
    /// JVM heap (`-Xmx`). Default: half the memory, a little less below 1536 MiB.
    #[arg(long, value_name = "MiB")]
    pub heap_mib: Option<u32>,
    /// Extra JVM argument after Propel's fixed flags (repeatable).
    #[arg(long = "java-arg", value_name = "ARG", allow_hyphen_values = true)]
    pub java_args: Vec<String>,
    /// Ready timeout.
    #[arg(long, value_name = "DUR", default_value = "300s")]
    pub timeout: HumanDuration,
    /// Keep the instance directory (logs, state.json) after exit.
    #[arg(long)]
    pub keep: bool,
    /// Don't place the VM in its own cgroup.
    #[arg(long)]
    pub no_cgroup: bool,
    /// Exit (and tear down) as soon as the server is ready instead of holding it.
    #[arg(long)]
    pub exit_when_ready: bool,
}

#[derive(Debug, Args)]
pub struct InstanceArg {
    /// The instance directory (default: the only one in the run dir's `instances`).
    #[arg(long, value_name = "DIR", env = "PROPEL_INSTANCE_DIR")]
    pub instance: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct DebugStepArgs {
    #[command(flatten)]
    pub instance: InstanceArg,
    /// Target = host wall clock + offset.
    #[arg(long, value_name = "DUR", default_value = "+0s", allow_hyphen_values = true)]
    pub offset: SignedDuration,
    /// Don't inject host entropy with the step.
    #[arg(long)]
    pub no_inject: bool,
    #[arg(long, value_name = "DUR", default_value = "10s")]
    pub timeout: HumanDuration,
}

#[derive(Debug, Args)]
pub struct DebugExecArgs {
    #[command(flatten)]
    pub instance: InstanceArg,
    #[command(flatten)]
    pub run: ExecOpts,
}

#[derive(Debug, Args)]
pub struct DebugLogsArgs {
    #[command(flatten)]
    pub instance: InstanceArg,
    #[arg(long, value_name = "OFFSET", default_value_t = 0)]
    pub from: u64,
    /// Keep streaming new lines (until the guest ends the stream or SIGINT).
    #[arg(short = 'f', long)]
    pub follow: bool,
}

#[derive(Debug, Args)]
pub struct DebugControlArgs {
    #[command(flatten)]
    pub instance: InstanceArg,
    /// The request without its id, e.g. `{"op":"health"}`.
    pub request: String,
    #[arg(long, value_name = "DUR", default_value = "30s")]
    pub timeout: HumanDuration,
}

/// Without INSTANCE, --all or --snapshot: the only running instance.
#[derive(Debug, Args)]
pub struct KillArgs {
    pub instances: Vec<String>,
    #[arg(long, conflicts_with = "instances")]
    pub all: bool,
    /// Kill every instance of this snapshot.
    #[arg(long)]
    pub snapshot: Option<String>,
    #[arg(long)]
    pub ignore_missing: bool,
    /// Kill a volume-backed instance even when its world can't be saved first (it keeps what
    /// its volume holds).
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Subcommand)]
pub enum SnapshotsCmd {
    /// List snapshots with their tiers and eligibility on this host.
    Ls {
        /// Also the bases that builds load changed plugins into: Propel makes and removes them itself.
        #[arg(long)]
        bases: bool,
    },
    /// Show one snapshot (id, unique id prefix, or name).
    Inspect { snapshot: String },
    /// Remove a snapshot and its hot and disk tiers.
    Rm {
        snapshot: String,
        /// Also kill instances restored from it.
        #[arg(long)]
        force: bool,
    },
    /// Remove leftovers, broken, unrestorable, expired and stale snapshots, and unreferenced
    /// recipes, images and blobs (but those changed within the grace, 10m by default). Never one
    /// a live instance, a volume or an asleep instance uses.
    Prune {
        /// Keep snapshots past their `expires_at`.
        #[arg(long, conflicts_with = "expired")]
        keep_expired: bool,
        /// Keep stale snapshots: ones this host can't restore for a reason other than expiry
        /// (a kernel, CPU or Propel upgrade changed the fingerprint, an image is missing or
        /// changed, a volume moved on).
        #[arg(long, conflicts_with = "stale")]
        keep_stale: bool,
        /// Expired snapshots are removed by default now; accepted so scripts keep working.
        #[arg(long, hide = true)]
        expired: bool,
        /// Stale snapshots are removed by default now; accepted so scripts keep working.
        #[arg(long, hide = true)]
        stale: bool,
        /// Keep only the N snapshots of each name that were built last (unnamed ones group by recipe). A
        /// checkpoint counts as built when the snapshot it came from was, if that is later.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        keep_last: Option<u32>,
        /// Report what would be removed; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Verify every snapshot's files in full (sha256 of vmstate, images and each disk-tier
        /// chunk) and remove the corrupt ones.
        #[arg(long)]
        verify: bool,
        /// Keep unreferenced recipes, images, blobs and caches changed this recently (an upload
        /// a build is about to use); `0s` removes them all. Default: the daemon's, 10m.
        #[arg(long, value_name = "DUR")]
        grace: Option<HumanDuration>,
        /// Prune the daemon's object store instead: expired, superseded and interrupted remote
        /// snapshots go; never one with an unexpired lease or that a known volume commits.
        #[arg(long, conflicts_with_all = ["keep_expired", "keep_stale", "keep_last", "verify", "grace"])]
        remote: bool,
    },
    /// Upload a snapshot to the daemon's object store (its manifest last), then record its
    /// remote tier.
    Push {
        snapshot: String,
        /// Then drop its local memory (hot file and chunks): it restores lazily from the store.
        #[arg(long)]
        drop_local: bool,
    },
    /// Fetch a snapshot's manifest, vmstate and index from the object store (never its memory:
    /// restores page that in lazily) and commit it here.
    Pull {
        /// A snapshot id, `<fingerprint>/<id>` under the daemon's store, or an http(s) URL of a
        /// snapshot's directory (read without credentials).
        remote: String,
        /// Also download the memory whole into a local disk tier (download-then-restore).
        #[arg(long)]
        chunks: bool,
        /// Pull an http(s) URL: you trust its publisher. Its VM state runs as root here and
        /// names the host files the VM opens, so a public snapshot is refused without this.
        #[arg(long)]
        trust_publisher: bool,
    },
    /// Verify a snapshot and rehydrate its hot tier from the disk tier when it is missing.
    Warm { snapshot: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MemoryBackingArg {
    Auto,
    #[value(alias = "hugetlb-2m")]
    Hugetlb,
    Uffd,
    #[value(name = "file-4k")]
    File4k,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HugepagesArg {
    Dynamic,
    Static,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RoomArg {
    Expected,
    Full,
}

/// `--http ADDR|off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpListen {
    Off,
    On(SocketAddr),
}

/// `serve --http`'s default: the address WSL2 forwards to Windows as it is.
pub const DEFAULT_HTTP: &str = "127.0.0.1:7171";

pub fn parse_http(s: &str) -> Result<HttpListen, String> {
    if s == "off" {
        return Ok(HttpListen::Off);
    }
    s.parse()
        .map(HttpListen::On)
        .map_err(|_| format!("{s:?}: expected ADDR:PORT or off"))
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// API socket [default: `propel.sock` in the run directory: /run/propel, on macOS ~/.propel/run].
    #[arg(long, value_name = "unix:PATH", value_parser = parse_host)]
    pub listen: Option<Host>,
    /// Token-authenticated HTTP listener (`off` to disable).
    #[arg(long, value_name = "ADDR|off", default_value = DEFAULT_HTTP, value_parser = parse_http)]
    pub http: HttpListen,
    /// Allow --http to bind a non-loopback address.
    #[arg(long)]
    pub http_allow_remote: bool,
    /// Run as a session daemon (no systemd, no delegated cgroup).
    #[arg(long)]
    pub session: bool,
    /// Exit after this long without instances, builds, disk tiers being written or requests.
    #[arg(long, value_name = "DUR")]
    pub idle_exit: Option<HumanDuration>,
    /// What runs instances, decided once at start: `auto` is Firecracker where KVM works,
    /// else gVisor when `propel-engine setup` installed it; on macOS it is Propel's own microVMs.
    #[arg(long, value_enum, default_value_t = BackendArg::Auto, env = "PROPEL_BACKEND")]
    pub backend: BackendArg,
    /// What a server's memory is made of, decided once at start: `auto` has the servers of a snapshot
    /// share its memory and copy what they change where the host does that well (`file-4k`: on bare
    /// metal), else gives each its own in 2 MiB pages (`hugetlb`), or in 4 KiB ones (`uffd`).
    #[arg(long, value_enum, default_value_t = MemoryBackingArg::Auto)]
    pub memory_backing: MemoryBackingArg,
    /// Whose the pool of 2 MiB pages is that `hugetlb` takes from: grown and handed back as servers need
    /// it, or set aside for Propel by you (`static`), which `auto` then uses.
    #[arg(long, value_enum, default_value_t = HugepagesArg::Dynamic)]
    pub hugepages: HugepagesArg,
    /// How much of its memory a server needs free to start: what its start loads and a quarter of it to
    /// grow (at least 256 MiB; `expected`), or all of it (`full`), so that all servers can use all of
    /// theirs at once. With 2 MiB pages and on gVisor it is always all of it.
    #[arg(long, value_enum, default_value_t = RoomArg::Expected)]
    pub room: RoomArg,
    /// Instances (and pre-built slots) at once, also when there is memory for more
    /// [default: min(--slots, 8)].
    #[arg(long, value_name = "N")]
    pub max_instances: Option<u32>,
    #[arg(long, value_name = "N", default_value_t = 8, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_SLOTS)))]
    pub slots: u32,
    #[arg(long, value_name = "P", default_value_t = 25600)]
    pub port_base: u16,
    /// Asleep instances whose game port stays answering (wake on join), beyond --max-instances.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_ASLEEP, value_parser = clap::value_parser!(u32).range(0..=i64::from(MAX_SLOTS)))]
    pub max_asleep: u32,
    /// S3-compatible object store for push, pull and lazy remote restores:
    /// `https://endpoint/bucket[/prefix]` (credentials from PROPEL_REMOTE_ACCESS_KEY_ID /
    /// PROPEL_REMOTE_SECRET_ACCESS_KEY or AWS_*, never the URL).
    #[arg(long, value_name = "URL", env = "PROPEL_REMOTE_URL")]
    pub remote_url: Option<String>,
    /// The store's SigV4 region (`auto` for R2) [default: PROPEL_REMOTE_REGION, else AWS_REGION, else us-east-1].
    #[arg(long, value_name = "REGION", requires = "remote_url")]
    pub remote_region: Option<String>,
    /// `path`: the bucket is the URL's first path segment; `virtual`: the host names it.
    #[arg(
        long,
        value_name = "path|virtual",
        default_value = "path",
        requires = "remote_url"
    )]
    pub remote_addressing: String,
    /// Push every hibernate snapshot to the store, not only `hibernate --push`.
    #[arg(long, requires = "remote_url")]
    pub remote_push_hibernate: bool,
    /// Don't pre-warm the last used snapshot's hot tier from its disk tier at start (by default
    /// it is, in the background, when it and one instance fit with nothing evicted and the host
    /// keeps enough RAM).
    #[arg(long)]
    pub no_prewarm: bool,
}

/// `--max-asleep`'s default.
pub const DEFAULT_MAX_ASLEEP: u32 = 64;

impl ServeArgs {
    /// Cross-flag rules clap can't express.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(Host::Http(_)) = self.listen {
            return Err("--listen takes unix:PATH (use --http for TCP)".into());
        }
        if let HttpListen::On(addr) = self.http
            && !addr.ip().is_loopback()
            && !self.http_allow_remote
        {
            return Err(format!(
                "--http {addr} is not loopback; pass --http-allow-remote to expose the API"
            ));
        }
        // Each slot has a block of host ports (§4.3), and the pool grows by one slot per
        // asleep instance's gateway (up to --max-asleep).
        let blocks = (self.slots + self.max_asleep).min(u32::from(MAX_SLOTS));
        if u32::from(self.port_base) + blocks * u32::from(PORTS_PER_SLOT) > 65_536 {
            return Err(format!(
                "--port-base {} + ({} slots + {} asleep) × {PORTS_PER_SLOT} ports exceeds 65535",
                self.port_base, self.slots, self.max_asleep
            ));
        }
        if let Some(m) = self.max_instances
            && (m == 0 || m > self.slots)
        {
            return Err(format!(
                "--max-instances must be in 1..={} (the slot count)",
                self.slots
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Subcommand)]
pub enum VmCmd {
    /// Start the distro and wait for its daemon (every command does this on demand).
    Start,
    /// Stop the distro (its instances end with it).
    Stop {
        /// Stop it even while instances or builds run.
        #[arg(long)]
        force: bool,
    },
    /// Show the distro and its daemon.
    Status,
    /// Open a shell in the distro (or run `-- COMMAND…` there).
    Shell {
        #[arg(last = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Delete the distro with everything in it (snapshots, images, the runtime).
    Destroy {
        /// Required: there is no undo.
        #[arg(long)]
        force: bool,
    },
    /// Set when the distro stops by itself. (Its CPUs and memory are WSL2's own setting:
    /// `%UserProfile%\.wslconfig`.)
    Config {
        /// Never taken, but answered with where that is set.
        #[arg(long = "memory", aliases = ["cpus", "disk"], hide = true, value_name = "N")]
        size: Vec<String>,
        /// Stop the distro after this long unused (`15m`, `1h`; `off` never does).
        #[arg(long, value_name = "DUR|off")]
        idle_timeout: Option<crate::wsl::guest::IdleTimeout>,
    },
    /// Install this build's daemon in the distro (done automatically when it is idle).
    Upgrade {
        /// Upgrade even while instances or builds run (they end).
        #[arg(long)]
        force: bool,
    },
}
