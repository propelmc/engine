//! What the host and `propel-guest-init` agree on before any socket exists: the fixed guest
//! identity (spec §4.3), the kernel command line (§4.1) and the server image's
//! `.propel/launch.json` (§4.2 step 2).
//!
//! A snapshot bakes the guest's IP and MAC into RAM, so every clone has the same identity and
//! isolation comes from one network namespace per running VM. These constants are therefore part
//! of the snapshot format: changing one invalidates every snapshot.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::Ipv4Addr;

/// `eth0` inside every guest.
pub const GUEST_IP: Ipv4Addr = Ipv4Addr::new(172, 16, 0, 2);
/// The TAP end inside the slot netns; the guest's default gateway.
pub const GUEST_GATEWAY: Ipv4Addr = Ipv4Addr::new(172, 16, 0, 1);
/// `172.16.0.0/30`: just the guest and its TAP.
pub const GUEST_PREFIX_LEN: u8 = 30;
/// Locally administered unicast MAC (`06:` prefix), fixed for the same reason as the IP.
pub const GUEST_MAC: &str = "06:00:AC:10:00:02";
pub const GUEST_HOSTNAME: &str = "propel-guest";
/// Firecracker's vsock guest CID.
pub const GUEST_CID: u32 = 3;
/// The game port inside the guest. Propel owns `server-port`, so it is always this.
pub const GAME_PORT: u16 = 25565;
/// The TAP inside every slot netns (Firecracker's `host_dev_name`).
pub const TAP: &str = "tap0";
/// The vsock socket, relative to the instance directory (Firecracker's cwd), so every clone of a
/// snapshot gets its own.
pub const VSOCK_UDS: &str = "v.sock";

/// The guest's root, server image and server working directory (§4.1).
pub const SERVER_LOWER_DIR: &str = "/srv/paper";
pub const SERVER_DIR: &str = "/srv/server";
/// Where init appends the JVM's stdout+stderr.
pub const PAPER_LOG: &str = "/run/paper.out";
/// Written by the STEP helper once the clock is stepped.
pub const READY_FILE: &str = "/run/propel-ready";
pub const RESOLV_CONF: &str = "/run/resolv.conf";
/// `/etc/hosts` is a symlink to this, which init writes per boot ([`hosts`]).
pub const HOSTS: &str = "/run/hosts";
/// The entries every guest's `/etc/hosts` carries: without `localhost` and the guest's own name,
/// Paper's `getLocalHost` stalls for minutes offline [A f9].
pub const HOSTS_BASE: &str = "127.0.0.1 localhost\n127.0.1.1 propel-guest\n::1 localhost\n";

/// The guest root filesystem layout the host builds and init relies on (`assets::rootfs` derives
/// its relative paths from these).
pub const GUEST_INIT: &str = "/sbin/propel-guest-init";
pub const JDK_DIR: &str = "/opt/jdk";
pub const JAVA: &str = "/opt/jdk/bin/java";
pub const AGENT_JAR: &str = "/opt/propel/propel-guard-agent.jar";
/// The flush plugin on the rootfs; durable mode links it into `<server>/plugins/` before Java
/// starts (never in a bake or run boot, so a snapshot's image never carries it).
pub const FLUSH_JAR: &str = "/opt/propel/propel-flush.jar";
/// Its name under `<server>/plugins/`.
pub const FLUSH_PLUGIN_LINK: &str = "plugins/propel-flush.jar";
/// Renews the JVM's random generators after a restore (`guest/renew`); a Java agent like the guard.
pub const RENEW_JAR: &str = "/opt/propel/propel-renew-agent.jar";
/// Where it listens, its argument: each connection is one renewal, answered by one line.
pub const RENEW_SOCKET: &str = "/run/propel-renew.sock";
/// Loads plugins into the server once it runs (`guest/load`); a Java agent like the guard.
pub const LOAD_JAR: &str = "/opt/propel/propel-load-agent.jar";
/// Where it listens, its argument: each connection is one request, a line with a directory.
pub const LOAD_SOCKET: &str = "/run/propel-load.sock";
/// The durable drive, relative to the instance directory (Firecracker's cwd): a symlink to the
/// volume's `disk.ext4`, so a snapshot restored in another instance dir finds the same volume.
pub const VOLUME_DRIVE: &str = "vol.ext4";
pub const JAVA_SECURITY: &str = "/opt/propel/java.security.override";
/// The drives in Firecracker's order: the root filesystem first, the server image second.
pub const ROOT_DEVICE: &str = "/dev/vda";
pub const SERVER_DEVICE: &str = "/dev/vdb";

// ---- kernel command line ------------------------------------------------------------------

/// The cmdline of every boot whose memory `prep` may work on (spec §4.1). There `init_on_free=1` is
/// non-negotiable: without it pre-snapshot prep frees nothing [H f8].
pub const KERNEL_CMDLINE: &str = "console=ttyS0 reboot=k panic=1 ro root=/dev/vda rootfstype=ext4 \
     init=/sbin/propel-guest-init quiet loglevel=3 init_on_free=1";
/// [`KERNEL_CMDLINE`] without `init_on_free=1`, for a boot that never gets a `prep`: the kernel
/// clears all of the guest's memory with it as it starts, 1.6–4 s of a 2 GiB guest's boot.
pub const KERNEL_CMDLINE_FAST: &str = "console=ttyS0 reboot=k panic=1 ro root=/dev/vda rootfstype=ext4 \
     init=/sbin/propel-guest-init quiet loglevel=3";
/// What a VM with less than [`SMALL_MIB`] gets too: its kernel accounts for the time lost for lack of memory,
/// by which guest init sees that a server starves. Not every VM, as servers seemed to tick some 4 % slower
/// with it (8 machines, from 0 to 18 %).
pub const PRESSURE: &str = "psi=1";
/// A VM with less memory than this, in MiB, is a small one.
pub const SMALL_MIB: u32 = 1536;
/// The cmdline token selecting the guest mode.
pub const MODE_TOKEN: &str = "propel.mode";

/// What guest init says on the console when the server ran out of memory, followed by what it had. The
/// host gives the line as the reason of whatever failed.
pub const OUT_OF_MEMORY: &str = "the server ran out of memory: ";
/// What it had when it ended because its Java heap was full (`its Java heap (-Xmx1G) is full`), and not the
/// VM.
pub const HEAP_FULL: &str = "its Java heap";
/// What guest init says, followed by the same, as soon as the server logs that its heap is full. It may run
/// on, so on its own that isn't yet the reason of what fails.
pub const HEAP_NOTE: &str = "the server logged that ";
/// What guest init says when the server has little memory left and waits for it much of the time. It may still
/// come up, so on its own this isn't the reason of what fails either.
pub const SHORT_NOTE: &str = "the server is short of memory";
/// What it says when the server's JVM has exited, followed by the code.
pub const JVM_EXITED: &str = "the JVM exited with ";
/// What it says once the server is up: nothing from before explains what fails from then on.
pub const IS_UP: &str = "the server is up";

/// Which boot the guest is in. The wire enum lives in [`crate::control::GuestMode`].
pub use crate::control::GuestMode;

/// The full cmdline for `mode`: bake and durable append `propel.mode=…`; a run boot is exactly
/// [`KERNEL_CMDLINE`].
pub fn kernel_cmdline(mode: GuestMode) -> String {
    boot_cmdline(mode, false, SMALL_MIB)
}

/// [`kernel_cmdline`] of a VM with `mem_mib`, on [`KERNEL_CMDLINE_FAST`] with `fast_boot`.
pub fn boot_cmdline(mode: GuestMode, fast_boot: bool, mem_mib: u32) -> String {
    let mut base = if fast_boot {
        KERNEL_CMDLINE_FAST
    } else {
        KERNEL_CMDLINE
    }
    .to_owned();
    if mem_mib < SMALL_MIB {
        base = format!("{base} {PRESSURE}");
    }
    match mode {
        GuestMode::Run => base,
        GuestMode::Bake => format!("{base} {MODE_TOKEN}=bake"),
        GuestMode::Durable => format!("{base} {MODE_TOKEN}=durable"),
    }
}

/// The guest mode named by a `/proc/cmdline`. The last `propel.mode=` wins, as with every kernel
/// parameter; an unknown value is an error, so a typo never silently boots the wrong mode.
pub fn parse_mode(cmdline: &str) -> Result<GuestMode, String> {
    let mut mode = GuestMode::Run;
    for tok in cmdline.split_ascii_whitespace() {
        if let Some(v) = tok.strip_prefix(MODE_TOKEN).and_then(|t| t.strip_prefix('=')) {
            mode = match v {
                "run" => GuestMode::Run,
                "bake" => GuestMode::Bake,
                "durable" => GuestMode::Durable,
                other => {
                    return Err(format!(
                        "unknown {MODE_TOKEN}={other:?} (expected run, bake or durable)"
                    ));
                }
            };
        }
    }
    Ok(mode)
}

// ---- gVisor ---------------------------------------------------------------------------------

/// A gVisor sandbox has no kernel cmdline: its guest init's mode is this environment variable
/// ([`gvisor_mode_env`]). Its presence alone tells the init it runs in gVisor.
pub const MODE_ENV: &str = "PROPEL_MODE";
/// The guest link's host end in the slot netns on gVisor: a veth whose peer is `eth0` in the
/// sandbox's own netns (Firecracker's is [`TAP`]).
pub const GVISOR_LINK: &str = "gv0";

/// The [`MODE_ENV`] value for `mode`; gVisor has no durable mode (`None`).
pub fn gvisor_mode_env(mode: GuestMode) -> Option<&'static str> {
    match mode {
        GuestMode::Run => Some("run-gvisor"),
        GuestMode::Bake => Some("bake-gvisor"),
        GuestMode::Durable => None,
    }
}

/// The mode a [`MODE_ENV`] value names; anything else is an error, so a typo never boots the
/// wrong mode.
pub fn parse_env_mode(v: &str) -> Result<GuestMode, String> {
    match v {
        "run-gvisor" => Ok(GuestMode::Run),
        "bake-gvisor" => Ok(GuestMode::Bake),
        other => Err(format!(
            "unknown {MODE_ENV}={other:?} (expected run-gvisor or bake-gvisor)"
        )),
    }
}

// ---- .propel/launch.json -------------------------------------------------------------------

pub const LAUNCH_SCHEMA: &str = "propel.launch/v1";
/// Relative to the server directory (part of the content-addressed server image).
pub const LAUNCH_PATH: &str = ".propel/launch.json";

/// Guest egress (§4.3). The host enforces it with the slot netns default route; the guest only
/// needs it for `/run/resolv.conf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchEgress {
    #[default]
    None,
    Nat,
}

impl LaunchEgress {
    /// The egress a boot in `mode` gets: a bake the image's bake egress ([`LaunchNetwork::bake`]:
    /// `nat` unless its server needs nothing from the network), a run boot the recipe's.
    pub fn for_mode(mode: GuestMode, net: &LaunchNetwork) -> LaunchEgress {
        match mode {
            GuestMode::Bake => net.bake,
            GuestMode::Run | GuestMode::Durable => net.egress,
        }
    }

    fn is_nat(&self) -> bool {
        *self == LaunchEgress::Nat
    }

    fn nat() -> LaunchEgress {
        LaunchEgress::Nat
    }
}

/// The server software an image starts: what its console, its flush and its `/etc/hosts` are.
/// Absent from `launch.json` for Paper, so a Paper image's launch config reads as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestServer {
    #[default]
    Paper,
    Folia,
    Purpur,
    Fabric,
    Vanilla,
    Velocity,
}

/// How a durable guest saves its world before a hibernate (spec §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushMechanism {
    /// The `propel-flush` plugin: everything, on the main thread (`guest/flush`).
    Plugin,
    /// Vanilla's console `save-all flush`, acknowledged by `Saved the game`.
    SaveAll,
}

impl GuestServer {
    pub fn is_paper(&self) -> bool {
        *self == GuestServer::Paper
    }

    /// Whether it takes plugins once it runs (`guest/load`). Folia refuses to, and the others have
    /// none of Bukkit's.
    pub fn loads_plugins_late(&self) -> bool {
        matches!(self, GuestServer::Paper | GuestServer::Purpur)
    }

    /// The console line that stops the server: Velocity has no `stop`.
    pub fn stop_command(&self) -> &'static str {
        match self {
            GuestServer::Velocity => "shutdown",
            _ => "stop",
        }
    }

    /// How a durable volume's world is flushed; `None`: it can't be (Folia's `World#save` writes
    /// nothing and it has no `save-all`; Velocity has no world).
    pub fn flush(&self) -> Option<FlushMechanism> {
        match self {
            GuestServer::Paper | GuestServer::Purpur => Some(FlushMechanism::Plugin),
            GuestServer::Fabric | GuestServer::Vanilla => Some(FlushMechanism::SaveAll),
            GuestServer::Folia | GuestServer::Velocity => None,
        }
    }

    /// Arguments after `-jar <jar>`: Velocity takes none.
    pub fn server_args(&self) -> Vec<String> {
        match self {
            GuestServer::Velocity => Vec::new(),
            _ => default_server_args(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchJava {
    /// The complete JVM argument list (Propel's fixed flags first, then the recipe's).
    pub args: Vec<String>,
    /// Relative to the server dir.
    #[serde(default = "default_jar")]
    pub jar: String,
    /// Arguments after `-jar <jar>`.
    #[serde(default = "default_server_args")]
    pub server_args: Vec<String>,
    /// Start `main_class` on `classpath` (`-cp`) instead of `-jar <jar>`: a Paperclip the host
    /// already patched ([`DirectLaunch`]). Absent for every other image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<DirectLaunch>,
}

/// A direct launch: `java <args> -cp <classpath> <main_class> <server_args>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectLaunch {
    /// A Java class name (`org.bukkit.craftbukkit.Main`).
    pub main_class: String,
    /// Plain relative paths (no `:`), joined with `:`.
    pub classpath: Vec<String>,
}

/// Whether `p` is a plain relative path inside the server dir: no empty, `.` or `..` component,
/// not absolute, no NUL.
fn plain_relative(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains('\0')
        && !p.split('/').any(|c| c.is_empty() || c == "." || c == "..")
}

/// Whether `s` is a Java binary class name: `.`-separated identifiers of ASCII letters, digits,
/// `_` and `$`, none starting with a digit.
fn java_class_name(s: &str) -> bool {
    s.len() <= 512
        && s.split('.').all(|id| {
            let mut cs = id.chars();
            cs.next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
                && cs.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        })
}

/// The server jar, relative to the server directory.
pub const SERVER_JAR: &str = "paper.jar";

fn default_jar() -> String {
    SERVER_JAR.into()
}

fn default_server_args() -> Vec<String> {
    vec!["--nogui".into()]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchNetwork {
    #[serde(default)]
    pub egress: LaunchEgress,
    /// Nameservers when `egress = nat`; ignored (and must be empty) offline.
    #[serde(default)]
    pub dns: Vec<Ipv4Addr>,
    /// The bake's egress: `nat` (the default, absent from the JSON) unless the image's server
    /// needs nothing from the network at its first start (a seeded Paperclip, Velocity).
    #[serde(
        default = "LaunchEgress::nat",
        skip_serializing_if = "LaunchEgress::is_nat",
        rename = "bake_egress"
    )]
    pub bake: LaunchEgress,
}

impl Default for LaunchNetwork {
    fn default() -> Self {
        LaunchNetwork {
            egress: LaunchEgress::None,
            dns: Vec::new(),
            bake: LaunchEgress::Nat,
        }
    }
}

impl LaunchNetwork {
    /// `/run/resolv.conf`: the proven offline config [A] (a dead local resolver that fails in
    /// one try) when egress is none, else the configured nameservers.
    pub fn resolv_conf(&self) -> String {
        match self.egress {
            LaunchEgress::None => "nameserver 127.0.0.1\noptions timeout:1 attempts:1\n".to_owned(),
            LaunchEgress::Nat => nameservers(&self.dns),
        }
    }

    /// A bake with egress (an unseeded Paperclip, Fabric's launcher), whatever the recipe's
    /// run egress, resolves through the recipe's nameservers, else [`BAKE_DNS`]; an offline bake
    /// gets the offline config.
    pub fn resolv_conf_for(&self, mode: GuestMode) -> String {
        match mode {
            GuestMode::Run | GuestMode::Durable => self.resolv_conf(),
            GuestMode::Bake if self.bake == LaunchEgress::None => Self::default().resolv_conf(),
            GuestMode::Bake if self.dns.is_empty() => nameservers(&BAKE_DNS),
            GuestMode::Bake => nameservers(&self.dns),
        }
    }
}

/// Nameservers of a bake whose recipe is offline (and so names none): two, because a bake that
/// can't resolve fails outright.
pub const BAKE_DNS: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8)];
/// Nameservers of a `nat` run that names none.
pub const DEFAULT_NAT_DNS: [Ipv4Addr; 1] = [Ipv4Addr::new(1, 1, 1, 1)];

fn nameservers(dns: &[Ipv4Addr]) -> String {
    let mut s: String = dns.iter().map(|d| format!("nameserver {d}\n")).collect();
    s.push_str("options timeout:2 attempts:2\n");
    s
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchVm {
    /// `/run` tmpfs cap: the overlay upper layer and the Paper log live here.
    pub run_mib: u32,
    pub tmp_mib: u32,
}

/// `vm.run_mib` / `vm.tmp_mib` defaults and minima (the recipe's `[vm]` uses the same).
pub const DEFAULT_RUN_MIB: u32 = 768;
pub const DEFAULT_TMP_MIB: u32 = 256;
/// The smallest tmpfs a guest can run with (overlay upper + logs need room).
pub const MIN_RUN_MIB: u32 = 64;
pub const MIN_TMP_MIB: u32 = 16;

impl Default for LaunchVm {
    fn default() -> Self {
        Self {
            run_mib: DEFAULT_RUN_MIB,
            tmp_mib: DEFAULT_TMP_MIB,
        }
    }
}

/// Everything the guest needs to start the server. Written by the host, read by init.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchConfig {
    pub schema: String,
    pub java: LaunchJava,
    #[serde(default)]
    pub network: LaunchNetwork,
    #[serde(default)]
    pub vm: LaunchVm,
    /// Whether the control channel's `exec` op (a root shell) is enabled.
    #[serde(default)]
    pub debug_exec: bool,
    /// The server software (absent: Paper).
    #[serde(default, skip_serializing_if = "GuestServer::is_paper")]
    pub server: GuestServer,
}

/// An invalid `launch.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchError(pub String);

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{LAUNCH_PATH}: {}", self.0)
    }
}

impl std::error::Error for LaunchError {}

impl LaunchConfig {
    pub fn new(java_args: Vec<String>) -> Self {
        Self {
            schema: LAUNCH_SCHEMA.into(),
            java: LaunchJava {
                args: java_args,
                jar: default_jar(),
                server_args: default_server_args(),
                direct: None,
            },
            network: LaunchNetwork::default(),
            vm: LaunchVm::default(),
            debug_exec: false,
            server: GuestServer::Paper,
        }
    }

    /// `/run/hosts` of a boot in `mode`: [`HOSTS_BASE`], plus the guest's own address for a
    /// Velocity with egress, whose reverse lookups would otherwise leave the guest (spec §5.4.5).
    pub fn hosts(&self, mode: GuestMode) -> String {
        let mut h = HOSTS_BASE.to_owned();
        if self.server == GuestServer::Velocity
            && LaunchEgress::for_mode(mode, &self.network) == LaunchEgress::Nat
        {
            h.push_str(&format!("{GUEST_IP} {GUEST_HOSTNAME}\n"));
        }
        h
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, LaunchError> {
        let c: LaunchConfig = serde_json::from_slice(bytes).map_err(|e| LaunchError(e.to_string()))?;
        c.validate()?;
        Ok(c)
    }

    pub fn to_json(&self) -> Vec<u8> {
        let mut v = serde_json::to_vec_pretty(self).expect("launch config serialises");
        v.push(b'\n');
        v
    }

    pub fn validate(&self) -> Result<(), LaunchError> {
        let bad = |m: String| Err(LaunchError(m));
        if self.schema != LAUNCH_SCHEMA {
            return bad(format!("schema {:?}, expected {LAUNCH_SCHEMA:?}", self.schema));
        }
        if self.java.args.is_empty() {
            return bad("java.args is empty".into());
        }
        for (what, list) in [
            ("java.args", &self.java.args),
            ("java.server_args", &self.java.server_args),
        ] {
            if let Some((i, a)) = list
                .iter()
                .enumerate()
                .find(|(_, a)| a.contains('\0') || a.is_empty())
            {
                return bad(format!("{what}[{i}] {a:?} is empty or contains NUL"));
            }
        }
        let jar = &self.java.jar;
        if !plain_relative(jar) {
            return bad(format!("java.jar {jar:?} must be a plain relative path"));
        }
        if let Some(d) = &self.java.direct {
            if !java_class_name(&d.main_class) {
                return bad(format!(
                    "java.direct.main_class {:?} is not a Java class name",
                    d.main_class
                ));
            }
            if d.classpath.is_empty() {
                return bad("java.direct.classpath is empty".into());
            }
            if let Some(c) = d.classpath.iter().find(|c| !plain_relative(c) || c.contains(':')) {
                return bad(format!(
                    "java.direct.classpath entry {c:?} must be a plain relative path without `:`"
                ));
            }
        }
        if self.network.egress == LaunchEgress::None && !self.network.dns.is_empty() {
            return bad("network.dns must be empty when egress is none".into());
        }
        if self.network.egress == LaunchEgress::Nat && self.network.dns.is_empty() {
            return bad("network.dns needs at least one nameserver when egress is nat".into());
        }
        if self.vm.run_mib < MIN_RUN_MIB || self.vm.tmp_mib < MIN_TMP_MIB {
            return bad(format!(
                "vm.run_mib must be ≥ {MIN_RUN_MIB} and vm.tmp_mib ≥ {MIN_TMP_MIB} (got {} / {})",
                self.vm.run_mib, self.vm.tmp_mib
            ));
        }
        Ok(())
    }

    /// `argv` of the server process (argv[0] is [`JAVA`]): `-jar <jar>`, or a direct launch's
    /// `-cp <classpath> <main class>`.
    pub fn java_argv(&self) -> Vec<String> {
        let mut v = vec![JAVA.to_owned()];
        v.extend(self.java.args.iter().cloned());
        match &self.java.direct {
            Some(d) => {
                v.push("-cp".into());
                v.push(d.classpath.join(":"));
                v.push(d.main_class.clone());
            }
            None => {
                v.push("-jar".into());
                v.push(self.java.jar.clone());
            }
        }
        v.extend(self.java.server_args.iter().cloned());
        v
    }

    /// The files the server's start needs, relative to the server dir: the jar, or a direct
    /// launch's class path.
    pub fn start_files(&self) -> Vec<&str> {
        match &self.java.direct {
            Some(d) => d.classpath.iter().map(String::as_str).collect(),
            None => vec![self.java.jar.as_str()],
        }
    }
}

// ---- for the hosts only -----------------------------------------------------------------------

/// [`GUEST_MAC`] as an Ethernet frame has it.
pub const GUEST_MAC_BYTES: [u8; 6] = mac(GUEST_MAC);

/// What the guest's serial console prints, in the instance directory.
pub const SERIAL_LOG: &str = "serial.log";

const fn mac(s: &str) -> [u8; 6] {
    const fn digit(b: u8) -> u8 {
        match b {
            b'0'..=b'9' => b - b'0',
            b'A'..=b'F' => b - b'A' + 10,
            _ => panic!("not a MAC address"),
        }
    }
    let (s, mut out, mut i) = (s.as_bytes(), [0; 6], 0);
    while i < out.len() {
        out[i] = digit(s[3 * i]) << 4 | digit(s[3 * i + 1]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> LaunchConfig {
        let mut c = LaunchConfig::new(vec![
            "-Xms1G".into(),
            "-Xmx1G".into(),
            "-XX:+UseG1GC".into(),
            "-javaagent:/opt/propel/propel-guard-agent.jar".into(),
        ]);
        c.debug_exec = true;
        c
    }

    #[test]
    fn gvisor_modes_round_trip_through_the_environment() {
        for m in [GuestMode::Run, GuestMode::Bake] {
            let v = gvisor_mode_env(m).unwrap();
            assert!(v.ends_with("-gvisor"));
            assert_eq!(parse_env_mode(v), Ok(m));
        }
        assert_eq!(
            gvisor_mode_env(GuestMode::Durable),
            None,
            "no durable mode on gVisor"
        );
        let e = parse_env_mode("durable-gvisor").unwrap_err();
        assert!(
            e.contains(MODE_ENV) && e.contains("run-gvisor or bake-gvisor"),
            "{e}"
        );
        assert!(parse_env_mode("").is_err());
    }

    #[test]
    fn cmdline_matches_the_spec_and_bake_appends_the_mode_token() {
        assert_eq!(
            kernel_cmdline(GuestMode::Run),
            "console=ttyS0 reboot=k panic=1 ro root=/dev/vda rootfstype=ext4 init=/sbin/propel-guest-init \
             quiet loglevel=3 init_on_free=1"
        );
        assert!(kernel_cmdline(GuestMode::Run).contains("init_on_free=1"));
        assert_eq!(
            kernel_cmdline(GuestMode::Bake),
            format!("{KERNEL_CMDLINE} propel.mode=bake")
        );
        assert_eq!(
            kernel_cmdline(GuestMode::Durable),
            format!("{KERNEL_CMDLINE} propel.mode=durable")
        );
        for m in [GuestMode::Run, GuestMode::Bake, GuestMode::Durable] {
            assert_eq!(parse_mode(&kernel_cmdline(m)), Ok(m));
        }
    }

    #[test]
    fn a_fast_boot_differs_only_in_init_on_free() {
        for m in [GuestMode::Run, GuestMode::Bake, GuestMode::Durable] {
            let (slow, fast) = (boot_cmdline(m, false, 2048), boot_cmdline(m, true, 2048));
            assert_eq!(slow, kernel_cmdline(m));
            assert!(!fast.contains("init_on_free"), "{fast}");
            assert_eq!(slow.replace(" init_on_free=1", ""), fast);
            assert_eq!(parse_mode(&fast), Ok(m));
        }
    }

    #[test]
    fn only_a_small_vm_accounts_for_memory_pressure() {
        for (m, fast) in [(GuestMode::Run, false), (GuestMode::Bake, true)] {
            let small = boot_cmdline(m, fast, SMALL_MIB - 1);
            assert!(small.contains(" psi=1"), "{small}");
            assert_eq!(small.replace(" psi=1", ""), boot_cmdline(m, fast, SMALL_MIB));
            assert_eq!(parse_mode(&small), Ok(m));
        }
    }

    #[test]
    fn egress_follows_the_recipe_except_in_a_bake() {
        let mut net = LaunchNetwork::default();
        assert_eq!(LaunchEgress::for_mode(GuestMode::Bake, &net), LaunchEgress::Nat);
        net.bake = LaunchEgress::None;
        assert_eq!(LaunchEgress::for_mode(GuestMode::Bake, &net), LaunchEgress::None);
        for m in [GuestMode::Run, GuestMode::Durable] {
            net.egress = LaunchEgress::None;
            assert_eq!(LaunchEgress::for_mode(m, &net), LaunchEgress::None);
            net.egress = LaunchEgress::Nat;
            assert_eq!(LaunchEgress::for_mode(m, &net), LaunchEgress::Nat);
        }
    }

    #[test]
    fn the_server_software_picks_console_verbs_flush_and_args() {
        use GuestServer::*;
        for s in [Paper, Folia, Purpur, Fabric, Vanilla] {
            assert_eq!(s.stop_command(), "stop");
            assert_eq!(s.server_args(), ["--nogui"]);
        }
        assert_eq!(Velocity.stop_command(), "shutdown");
        assert!(Velocity.server_args().is_empty());
        assert_eq!(Paper.flush(), Some(FlushMechanism::Plugin));
        assert_eq!(Purpur.flush(), Some(FlushMechanism::Plugin));
        assert_eq!(Fabric.flush(), Some(FlushMechanism::SaveAll));
        assert_eq!(Vanilla.flush(), Some(FlushMechanism::SaveAll));
        assert_eq!(Folia.flush(), None);
        assert_eq!(Velocity.flush(), None);
        assert!(Paper.is_paper() && !Fabric.is_paper());
        // Paper is the default and stays out of the JSON; the others are named.
        let mut c = sample();
        assert!(!String::from_utf8(c.to_json()).unwrap().contains("\"server\""));
        c.server = Velocity;
        let j = String::from_utf8(c.to_json()).unwrap();
        assert!(j.contains("\"server\": \"velocity\""), "{j}");
        assert_eq!(LaunchConfig::parse(j.as_bytes()).unwrap().server, Velocity);
    }

    #[test]
    fn hosts_are_the_base_entries_plus_a_velocity_guest_with_egress() {
        let mut c = sample();
        assert_eq!(c.hosts(GuestMode::Run), HOSTS_BASE);
        assert!(HOSTS_BASE.contains("127.0.0.1 localhost\n"));
        c.server = GuestServer::Velocity;
        assert_eq!(c.hosts(GuestMode::Run), HOSTS_BASE, "offline: nothing to add");
        c.network.egress = LaunchEgress::Nat;
        c.network.dns = vec![Ipv4Addr::new(1, 1, 1, 1)];
        let h = c.hosts(GuestMode::Run);
        assert!(
            h.starts_with(HOSTS_BASE) && h.ends_with("172.16.0.2 propel-guest\n"),
            "{h}"
        );
        // Its bake runs offline: nothing added there.
        c.network.bake = LaunchEgress::None;
        assert_eq!(c.hosts(GuestMode::Bake), HOSTS_BASE);
        c.server = GuestServer::Paper;
        assert_eq!(c.hosts(GuestMode::Run), HOSTS_BASE);
    }

    #[test]
    fn mode_parsing_defaults_to_run_last_wins_and_rejects_typos() {
        assert_eq!(parse_mode(""), Ok(GuestMode::Run));
        assert_eq!(parse_mode("quiet propel.mode=run\n"), Ok(GuestMode::Run));
        assert_eq!(parse_mode("propel.mode=bake propel.mode=run"), Ok(GuestMode::Run));
        assert_eq!(
            parse_mode("propel.mode=run propel.mode=bake"),
            Ok(GuestMode::Bake)
        );
        // Only a whole token counts.
        assert_eq!(parse_mode("xpropel.mode=bake"), Ok(GuestMode::Run));
        let e = parse_mode("propel.mode=Bake").unwrap_err();
        assert!(e.contains("unknown propel.mode=\"Bake\""), "{e}");
        assert!(parse_mode("propel.mode=").is_err());
    }

    #[test]
    fn launch_config_round_trips_and_applies_defaults() {
        let c = sample();
        let back = LaunchConfig::parse(&c.to_json()).unwrap();
        assert_eq!(back, c);
        // Minimal form: everything but schema and java.args defaults.
        let min =
            LaunchConfig::parse(br#"{"schema":"propel.launch/v1","java":{"args":["-Xmx1G"]}}"#).unwrap();
        assert_eq!(min.java.jar, SERVER_JAR);
        assert_eq!(min.java.server_args, ["--nogui"]);
        assert_eq!(min.network, LaunchNetwork::default());
        assert_eq!(
            min.vm,
            LaunchVm {
                run_mib: 768,
                tmp_mib: 256
            }
        );
        assert!(!min.debug_exec);
        assert_eq!(
            min.java_argv(),
            ["/opt/jdk/bin/java", "-Xmx1G", "-jar", "paper.jar", "--nogui"]
        );
    }

    fn direct(main: &str, cp: &[&str]) -> DirectLaunch {
        DirectLaunch {
            main_class: main.into(),
            classpath: cp.iter().map(|c| (*c).to_owned()).collect(),
        }
    }

    #[test]
    fn a_direct_launch_starts_the_main_class_on_its_class_path() {
        let mut c = sample();
        assert_eq!(c.start_files(), ["paper.jar"]);
        c.java.direct = Some(direct(
            "org.bukkit.craftbukkit.Main",
            &["versions/26.3/paper-26.3.jar", "libraries/a/b-1.jar"],
        ));
        let back = LaunchConfig::parse(&c.to_json()).unwrap();
        assert_eq!(back, c);
        let argv = back.java_argv();
        let n = argv.len();
        assert_eq!(
            &argv[n - 4..],
            [
                "-cp",
                "versions/26.3/paper-26.3.jar:libraries/a/b-1.jar",
                "org.bukkit.craftbukkit.Main",
                "--nogui"
            ]
        );
        assert!(!argv.contains(&"-jar".to_owned()));
        assert_eq!(
            back.start_files(),
            ["versions/26.3/paper-26.3.jar", "libraries/a/b-1.jar"]
        );
        // Absent from an image that starts its jar.
        assert!(!String::from_utf8(sample().to_json()).unwrap().contains("direct"));
        assert!(java_class_name("io.papermc.paperclip.Main$1") && java_class_name("_x"));
    }

    #[test]
    fn launch_config_rejects_every_invalid_shape() {
        type Break = Box<dyn Fn(&mut LaunchConfig)>;
        let cases: Vec<(&str, Break)> = vec![
            ("schema", Box::new(|c| c.schema = "propel.launch/v2".into())),
            ("java.args is empty", Box::new(|c| c.java.args.clear())),
            ("java.args[1]", Box::new(|c| c.java.args[1] = "a\0b".into())),
            ("java.args[0]", Box::new(|c| c.java.args[0].clear())),
            (
                "java.server_args[0]",
                Box::new(|c| c.java.server_args = vec![String::new()]),
            ),
            ("java.jar", Box::new(|c| c.java.jar = "/abs.jar".into())),
            ("java.jar", Box::new(|c| c.java.jar = "../x.jar".into())),
            ("java.jar", Box::new(|c| c.java.jar = "a//b.jar".into())),
            ("java.jar", Box::new(|c| c.java.jar = "./x.jar".into())),
            ("java.jar", Box::new(|c| c.java.jar = String::new())),
            ("java.jar", Box::new(|c| c.java.jar = "x\0.jar".into())),
            (
                "java.direct.main_class",
                Box::new(|c| c.java.direct = Some(direct("org.x.1Main", &["a.jar"]))),
            ),
            (
                "java.direct.main_class",
                Box::new(|c| c.java.direct = Some(direct("org..Main", &["a.jar"]))),
            ),
            (
                "java.direct.main_class",
                Box::new(|c| c.java.direct = Some(direct(&"a".repeat(513), &["a.jar"]))),
            ),
            (
                "java.direct.classpath is empty",
                Box::new(|c| c.java.direct = Some(direct("Main", &[]))),
            ),
            (
                "java.direct.classpath entry",
                Box::new(|c| c.java.direct = Some(direct("Main", &["a.jar", "../b.jar"]))),
            ),
            (
                "java.direct.classpath entry",
                Box::new(|c| c.java.direct = Some(direct("Main", &["a.jar:b.jar"]))),
            ),
            (
                "java.direct.classpath entry",
                Box::new(|c| c.java.direct = Some(direct("Main", &["/abs.jar"]))),
            ),
            (
                "must be empty",
                Box::new(|c| c.network.dns = vec![Ipv4Addr::new(1, 1, 1, 1)]),
            ),
            (
                "at least one nameserver",
                Box::new(|c| c.network.egress = LaunchEgress::Nat),
            ),
            ("vm.run_mib", Box::new(|c| c.vm.run_mib = MIN_RUN_MIB - 1)),
            ("vm.run_mib", Box::new(|c| c.vm.tmp_mib = MIN_TMP_MIB - 1)),
        ];
        for (want, f) in cases {
            let mut c = sample();
            f(&mut c);
            let e = c.validate().unwrap_err();
            assert!(e.to_string().contains(want), "{want}: {e}");
            assert!(e.to_string().starts_with(".propel/launch.json: "));
            // parse() validates too.
            assert!(LaunchConfig::parse(&c.to_json()).is_err());
        }
        for bad in [
            &b"not json"[..],
            br#"{"schema":"propel.launch/v1","java":{"args":["x"]},"extra":1}"#,
            br#"{"schema":"propel.launch/v1","java":{"args":["x"],"jvm":1}}"#,
            br#"{"schema":"propel.launch/v1","java":{"args":["x"]},"network":{"egress":"bridge"}}"#,
            br#"{"schema":"propel.launch/v1","java":{"args":["x"]},"network":{"egress":"nat","dns":["dns.example"]}}"#,
        ] {
            assert!(LaunchConfig::parse(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn resolv_conf_is_the_proven_offline_config_or_the_nameservers() {
        let mut c = sample();
        assert_eq!(
            c.network.resolv_conf(),
            "nameserver 127.0.0.1\noptions timeout:1 attempts:1\n"
        );
        assert_eq!(LaunchNetwork::default().resolv_conf(), c.network.resolv_conf());
        c.network.egress = LaunchEgress::Nat;
        c.network.dns = vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)];
        c.validate().unwrap();
        let nat = c.network.resolv_conf();
        assert_eq!(
            nat,
            "nameserver 1.1.1.1\nnameserver 9.9.9.9\noptions timeout:2 attempts:2\n"
        );
        assert_eq!(serde_json::to_value(LaunchEgress::Nat).unwrap(), "nat");
        assert_eq!(c.network.resolv_conf_for(GuestMode::Run), nat);
        assert_eq!(c.network.resolv_conf_for(GuestMode::Durable), nat);
        assert_eq!(c.network.resolv_conf_for(GuestMode::Bake), nat);
        // An offline recipe still bakes online, through the default resolvers.
        assert_eq!(
            LaunchNetwork::default().resolv_conf_for(GuestMode::Bake),
            "nameserver 1.1.1.1\nnameserver 8.8.8.8\noptions timeout:2 attempts:2\n"
        );
        // Unless its bake is offline (a seeded Paperclip): then it gets the offline config.
        c.network.bake = LaunchEgress::None;
        assert_eq!(
            c.network.resolv_conf_for(GuestMode::Bake),
            "nameserver 127.0.0.1\noptions timeout:1 attempts:1\n"
        );
        let j = String::from_utf8(c.to_json()).unwrap();
        assert!(j.contains("\"bake_egress\": \"none\""), "{j}");
        assert_eq!(
            LaunchConfig::parse(j.as_bytes()).unwrap().network.bake,
            LaunchEgress::None
        );
        assert!(
            !String::from_utf8(sample().to_json())
                .unwrap()
                .contains("bake_egress")
        );
    }

    #[test]
    fn the_cmdline_and_paths_agree_with_the_layout_constants() {
        assert!(KERNEL_CMDLINE.contains(&format!(" init={GUEST_INIT} ")));
        assert!(KERNEL_CMDLINE.contains(&format!(" root={ROOT_DEVICE} ")));
        assert!(JAVA.starts_with(&format!("{JDK_DIR}/bin/")), "{JAVA}");
        assert_eq!(LaunchConfig::new(vec!["-X".into()]).java.jar, SERVER_JAR);
    }

    #[test]
    fn identity_constants_are_consistent() {
        // The gateway and the guest share the /30.
        let mask = u32::MAX << (32 - GUEST_PREFIX_LEN);
        assert_eq!(u32::from(GUEST_IP) & mask, u32::from(GUEST_GATEWAY) & mask);
        assert_ne!(GUEST_IP, GUEST_GATEWAY);
        // Locally administered unicast MAC whose tail spells the IP (AC.10.00.02 = 172.16.0.2).
        let b: Vec<u8> = GUEST_MAC
            .split(':')
            .map(|h| u8::from_str_radix(h, 16).unwrap())
            .collect();
        assert_eq!(b, GUEST_MAC_BYTES);
        assert_eq!(b[0] & 0b11, 0b10);
        assert_eq!(&b[2..], &GUEST_IP.octets());
    }
}
