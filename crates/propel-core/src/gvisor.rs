//! The gVisor backend (`runsc`, systrap platform) for hosts without KVM.
//!
//! An instance is a sandbox instead of a microVM; everything around it stays: the slot netns
//! with its DNAT and isolation rules, the forwarder, the guest init, the control channel, the
//! snapshot store. What differs:
//!
//! - **Root.** A sandbox's root is a host directory, not a block device: the rootfs image
//!   unpacked once (`debugfs rdump`, no mount) and, per server image, that tree hard-linked
//!   with the image's server dir unpacked into `srv/server` ([`root_key`]). The sandbox never
//!   writes it: its writes go to a memory overlay (`--overlay2=root:memory`), so they are part
//!   of a checkpoint and the hard-linked trees stay shared.
//! - **Network.** The slot netns's guest link is the veth `gv0` (172.16.0.1/30) instead of
//!   `tap0`; its peer `eth0` (172.16.0.2/30, the fixed guest MAC) sits in the sandbox's own
//!   netns `propel-g<n>`, rebuilt before every run or restore ([`plumb_plan`]). gVisor's
//!   netstack (`--network=sandbox`) owns `eth0`, so the guest's TCP state is checkpointed with
//!   it.
//! - **Control.** TCP port 52 on the sandbox's netstack: the one transport that survives
//!   checkpoint → restore (a host Unix socket can't be saved). The instance dir's `v.sock` is a
//!   regular file naming `10.201.<n>.2:52` ([`crate::vsock::write_tcp_endpoint`]), and the
//!   host rejects port 52 from anyone but root ([`control_guard_rule`]). There is no STEP: a
//!   sandbox's clock is the host's, so `--clock-offset` and `--clock-from snapshot` are refused.
//! - **Snapshot.** pause → `runsc checkpoint --compression=none` → `runsc delete --force`:
//!   `checkpoint.img` is the snapshot's `vmstate`, `pages.img` its memory (the hot tier, and the
//!   zstd-1 disk tier like any other), `pages_meta.img` rides along. There is no resume: a
//!   paused sandbox is only checkpointed or deleted.
//! - **Restore.** `runsc restore --background=false` copies every page into the sandbox's own
//!   memory file before it runs: nothing is shared between instances (the `memfd` backing), so
//!   admission reserves each instance's whole memory against RAM.
//!
//! `runsc` runs in the foreground on an `fc-spawner` thread, like Firecracker: its sandbox dies
//! with it (runsc sets PDEATHSIG on an attached sandbox), so a daemon's death leaves no sandbox.

use crate::digest::Digest;
use crate::net::slots::Slot;
use propel_proto::guest::{self, GUEST_GATEWAY, GUEST_IP, GUEST_MAC, GUEST_PREFIX_LEN, GuestMode};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub mod host;

/// What `doctor` and `serve` say about the backend.
pub const SUMMARY: &str = "no KVM: gVisor (no page sharing, ~1.5 GiB per Paper instance)";
/// The same, when `--backend gvisor` forced it on a host with KVM.
pub const FORCED: &str = "gVisor (--backend gvisor; no page sharing, ~1.5 GiB per Paper instance)";

/// `runsc`'s global flags besides `--root`: the platform without KVM, gVisor's own netstack
/// (checkpointable TCP), and the root's writes kept in sandbox memory.
pub const GLOBAL_FLAGS: [&str; 3] = [
    "--platform=systrap",
    "--network=sandbox",
    "--overlay2=root:memory",
];
/// The instance dir's `runsc --root` (its state, and the `null-netns` mount runsc makes there).
pub const STATE_DIR: &str = "runsc";
/// The instance dir's OCI bundle (`config.json`).
pub const BUNDLE_DIR: &str = "bundle";
/// What `runsc checkpoint` writes.
pub const CHECKPOINT_IMG: &str = "checkpoint.img";
pub const PAGES_IMG: &str = "pages.img";
pub const PAGES_META_IMG: &str = "pages_meta.img";
/// The shm dir holding each restore's image dir (`<shm>/gvisor/<instance>`).
pub const IMAGES_DIR: &str = "gvisor";
/// The most of `launch.json` the host reads from a sandbox root (the guest could have written
/// it during the bake).
pub const LAUNCH_MAX: u64 = 1 << 20;
/// The nsfs bind mount runsc leaves in its `--root`.
pub const NULL_NETNS: &str = "null-netns";
/// The sandbox's own netns: `propel-g<n>` for slot `n`.
pub const INNER_PREFIX: &str = "propel-g";
/// The cgroup v2 mount an OCI `cgroupsPath` is relative to (`fc::cgroup::CGROUP_ROOT` on Linux).
const CGROUP_FS: &str = "/sys/fs/cgroup";
/// The guest's interface in it.
pub const INNER_LINK: &str = "eth0";
/// The guest init's capabilities: files of any owner (`forget_player`, the JVM's dirs), the
/// control port below 1024, a `jcmd` run in the guest (`SYS_PTRACE`), signals to its children.
pub const CAPABILITIES: [&str; 9] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_PTRACE",
];
/// The guest's open-file limit (a Minecraft server with many plugins needs more than 1024).
pub const NOFILE: u64 = 1 << 16;
/// The CFS period the CPU quota is a multiple of.
pub const CPU_PERIOD_US: u64 = 100_000;

/// The installed gVisor runtime, as the daemon and the build use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    pub runsc: PathBuf,
    /// The installed rootfs image (`runtime/rootfs/<hash>.ext4`).
    pub rootfs_image: PathBuf,
    /// Where it is unpacked ([`crate::assets::AssetStore::gvisor_rootfs_dir`]).
    pub rootfs_dir: PathBuf,
    /// Where sandbox roots live ([`crate::assets::AssetStore::gvisor_roots`]).
    pub roots: PathBuf,
    /// The gVisor `assets_hash`: a root is only ever built from its own rootfs.
    pub assets_hash: Digest,
}

impl Runtime {
    /// The runtime an install record describes (`None` for a Firecracker install).
    pub fn from_installed(
        a: &crate::assets::installed::InstalledAssets,
        store: &crate::assets::AssetStore,
    ) -> Option<Runtime> {
        let runsc = a.runsc.as_ref()?;
        Some(Runtime {
            runsc: runsc.path.clone(),
            rootfs_image: a.rootfs.path.clone(),
            rootfs_dir: store.gvisor_rootfs_dir(&a.assets_hash),
            roots: store.gvisor_roots(),
            assets_hash: a.assets_hash,
        })
    }

    /// Where the sandbox root for server image `image` (identified by `ident`, see
    /// [`root_key`]) lives.
    pub fn root_dir(&self, image: &Path, ident: &str) -> PathBuf {
        self.roots.join(root_key(&self.assets_hash, image, ident))
    }
}

/// A sandbox root's directory name: one per (rootfs, server image file). An image is named by
/// its bake key and never changes once published, but `prune` may remove it and a later bake
/// publish different bytes under the same name, so `ident` (the file's device, inode, size and
/// mtime) tells the two apart: a restore never runs on a previous bake's root.
pub fn root_key(assets_hash: &Digest, image: &Path, ident: &str) -> String {
    let d = crate::digest::Sha256Hex::of(format!("{assets_hash}\n{}\n{ident}", image.display()).as_bytes());
    format!("r-{}", &d.to_string()[..32])
}

/// Whether guest ports `ports` include the control port (refused on gVisor: a slot port is
/// forwarded by the root daemon, past the host's guard).
pub fn exposes_control(mut ports: impl Iterator<Item = u16>) -> bool {
    ports.any(|p| u32::from(p) == propel_proto::vsock::CONTROL_PORT)
}

/// `launch.json` of the server dir `server` beneath `base` (`server` relative, possibly
/// empty). The guest may have written it during the bake, so no component may be a symlink,
/// the file must be a regular one (opened without following a link) and at most
/// [`LAUNCH_MAX`] bytes are read.
pub fn read_launch(base: &Path, server: &Path) -> crate::Result<guest::LaunchConfig> {
    use crate::PropelError;
    use std::io::Read;
    let rel = server.join(guest::LAUNCH_PATH);
    let p = base.join(&rel);
    crate::fsx::check_no_symlinks(base, &rel)?;
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let f = o.open(&p).map_err(|e| PropelError::io("read", &p, e))?;
    let meta = f.metadata().map_err(|e| PropelError::io("stat", &p, e))?;
    if !meta.is_file() || meta.len() > LAUNCH_MAX {
        return Err(PropelError::Internal(format!(
            "{}: not a regular file of at most {LAUNCH_MAX} bytes",
            p.display()
        )));
    }
    let mut b = Vec::new();
    f.take(LAUNCH_MAX)
        .read_to_end(&mut b)
        .map_err(|e| PropelError::io("read", &p, e))?;
    guest::LaunchConfig::parse(&b).map_err(|e| PropelError::Internal(format!("{}: {e}", p.display())))
}

/// The sandbox netns of slot `slot`.
pub fn inner_netns(slot: &Slot) -> String {
    format!("{INNER_PREFIX}{}", slot.n)
}

/// The control port's address for slot `slot`, as the host reaches it (the slot's DNAT).
pub fn control_addr(slot: &Slot) -> std::net::SocketAddr {
    std::net::SocketAddr::from((slot.direct_ip(), propel_proto::vsock::CONTROL_PORT as u16))
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| (*x).to_owned()).collect()
}

/// Removes the previous sandbox's link and netns (best effort: either may be gone). The veth
/// goes first: deleting a netns destroys its veth asynchronously, and a new `gv0` would collide.
pub fn unplumb_plan(slot: &Slot) -> Vec<Vec<String>> {
    let (ns, inner) = (slot.netns(), inner_netns(slot));
    vec![
        s(&["ip", "-n", &ns, "link", "del", guest::GVISOR_LINK]),
        s(&["ip", "netns", "del", &inner]),
    ]
}

/// Builds the sandbox netns for slot `slot` from nothing: `eth0` with the fixed guest identity,
/// its peer `gv0` as the slot's guest link.
pub fn plumb_plan(slot: &Slot) -> Vec<Vec<String>> {
    let (ns, inner) = (slot.netns(), inner_netns(slot));
    let ip_in = |args: &[&str]| {
        let mut v = s(&["ip", "-n", &inner]);
        v.extend(s(args));
        v
    };
    let guest = format!("{GUEST_IP}/{GUEST_PREFIX_LEN}");
    let gateway = format!("{GUEST_GATEWAY}/{GUEST_PREFIX_LEN}");
    vec![
        s(&["ip", "netns", "add", &inner]),
        ip_in(&[
            "link",
            "add",
            INNER_LINK,
            "type",
            "veth",
            "peer",
            "name",
            guest::GVISOR_LINK,
            "netns",
            &ns,
        ]),
        ip_in(&["link", "set", INNER_LINK, "address", GUEST_MAC]),
        ip_in(&["addr", "add", &guest, "dev", INNER_LINK]),
        ip_in(&["link", "set", INNER_LINK, "up"]),
        ip_in(&["link", "set", "lo", "up"]),
        ip_in(&["route", "add", "default", "via", &GUEST_GATEWAY.to_string()]),
        s(&[
            "ip",
            "-n",
            &ns,
            "addr",
            "add",
            &gateway,
            "dev",
            guest::GVISOR_LINK,
        ]),
        s(&["ip", "-n", &ns, "link", "set", guest::GVISOR_LINK, "up"]),
    ]
}

/// The host rule that keeps the control port root's: guests' control listeners are reachable
/// at `10.201.<n>.2:52` from the host, so `OUTPUT` rejects port 52 there from any other user.
/// `op` is `-C`, `-I` or `-D`.
pub fn control_guard_rule(op: &str, slots_cidr: &str) -> Vec<String> {
    let port = propel_proto::vsock::CONTROL_PORT.to_string();
    s(&[
        "iptables",
        "-w",
        op,
        "OUTPUT",
        "-p",
        "tcp",
        "-d",
        slots_cidr,
        "--dport",
        &port,
        "-m",
        "owner",
        "!",
        "--uid-owner",
        "0",
        "-j",
        "REJECT",
    ])
}

/// `runsc`'s global arguments with state dir `state`.
pub fn global_args(state: &Path) -> Vec<String> {
    let mut v = vec![format!("--root={}", state.display())];
    v.extend(GLOBAL_FLAGS.iter().map(|f| (*f).to_owned()));
    v
}

/// What a sandbox runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSpec {
    /// The container id (the instance's id).
    pub id: String,
    /// The instance dir: `runsc/`, `bundle/`, `v.sock`, the logs.
    pub dir: PathBuf,
    /// The read-only root.
    pub root: PathBuf,
    /// A bake's server dir, bind-mounted read-write over `/srv/server`.
    pub server_bind: Option<PathBuf>,
    pub mode: GuestMode,
    pub vcpus: u32,
    pub mem_mib: u32,
    /// The guest's `/run` and `/tmp` sizes (`launch.json`).
    pub run_mib: u32,
    pub tmp_mib: u32,
    /// Slot `n`: the sandbox joins `propel-g<n>`.
    pub slot: u16,
    /// The instance's cgroup (under `/sys/fs/cgroup`), when it has one: the sandbox joins it
    /// rather than a top-level cgroup of runsc's own, so its memory counts there and the
    /// instance's teardown kills it.
    pub cgroup: Option<PathBuf>,
}

impl SandboxSpec {
    pub fn state_dir(&self) -> PathBuf {
        self.dir.join(STATE_DIR)
    }

    pub fn bundle_dir(&self) -> PathBuf {
        self.dir.join(BUNDLE_DIR)
    }

    /// The OCI runtime spec (`bundle/config.json`). A restore writes the same one its
    /// checkpoint ran with (the mounts and the root must match).
    pub fn oci_config(&self) -> Value {
        let mode = guest::gvisor_mode_env(self.mode).unwrap_or("run-gvisor");
        let caps: Vec<&str> = CAPABILITIES.to_vec();
        let tmpfs = |dst: &str, mib: u32, mode: &str| {
            json!({"destination": dst, "type": "tmpfs", "source": "tmpfs",
                   "options": ["nosuid", "nodev", format!("size={mib}m"), format!("mode={mode}")]})
        };
        let mut mounts = vec![
            json!({"destination": "/proc", "type": "proc", "source": "proc"}),
            json!({"destination": "/dev", "type": "tmpfs", "source": "tmpfs", "options": ["nosuid", "mode=755"]}),
            json!({"destination": "/sys", "type": "sysfs", "source": "sysfs", "options": ["nosuid", "noexec", "nodev", "ro"]}),
            tmpfs("/run", self.run_mib, "0755"),
            tmpfs("/tmp", self.tmp_mib, "1777"),
        ];
        if let Some(b) = &self.server_bind {
            mounts.push(json!({"destination": guest::SERVER_DIR, "type": "bind",
                               "source": b, "options": ["rbind", "rw"]}));
        }
        let netns = Path::new(crate::net::slots::NETNS_DIR).join(format!("{INNER_PREFIX}{}", self.slot));
        let mut config = json!({
            "ociVersion": "1.0.2",
            "process": {
                "terminal": false,
                "user": {"uid": 0, "gid": 0},
                "args": [guest::GUEST_INIT],
                "env": [
                    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                    "HOME=/root",
                    "TERM=linux",
                    format!("{}={mode}", guest::MODE_ENV),
                ],
                "cwd": "/",
                "capabilities": {"bounding": caps, "effective": caps, "permitted": caps},
                "rlimits": [{"type": "RLIMIT_NOFILE", "hard": NOFILE, "soft": NOFILE}],
            },
            // Writable to the guest, never on the host: `--overlay2=root:memory` keeps every
            // write in the sandbox's memory (a read-only root would skip the overlay), so the
            // hardlinked roots stay shared.
            "root": {"path": self.root, "readonly": false},
            "hostname": guest::GUEST_HOSTNAME,
            "mounts": mounts,
            "linux": {
                "namespaces": [
                    {"type": "pid"}, {"type": "ipc"}, {"type": "uts"}, {"type": "mount"},
                    {"type": "network", "path": netns},
                ],
                "resources": {
                    "memory": {"limit": u64::from(self.mem_mib) << 20},
                    "cpu": {"quota": u64::from(self.vcpus.max(1)) * CPU_PERIOD_US, "period": CPU_PERIOD_US},
                },
            },
        });
        if let Some(rel) = self
            .cgroup
            .as_deref()
            .and_then(|c| c.strip_prefix(CGROUP_FS).ok())
        {
            config["linux"]["cgroupsPath"] = json!(format!("/{}", rel.display()));
        }
        config
    }

    /// `runsc run` in the foreground (its sandbox dies with it).
    pub fn run_args(&self) -> Vec<String> {
        let mut v = global_args(&self.state_dir());
        v.extend([
            "run".into(),
            format!("--bundle={}", self.bundle_dir().display()),
            self.id.clone(),
        ]);
        v
    }

    /// `runsc restore` from `image` in the foreground, every page loaded before it runs.
    pub fn restore_args(&self, image: &Path) -> Vec<String> {
        let mut v = global_args(&self.state_dir());
        v.extend([
            "restore".into(),
            format!("--bundle={}", self.bundle_dir().display()),
            format!("--image-path={}", image.display()),
            "--background=false".into(),
            self.id.clone(),
        ]);
        v
    }
}

/// `runsc pause`.
pub fn pause_args(state: &Path, id: &str) -> Vec<String> {
    let mut v = global_args(state);
    v.extend(["pause".into(), id.to_owned()]);
    v
}

/// `runsc checkpoint` of a paused sandbox into `dst`, uncompressed (the hot tier is the file
/// itself). Never `--leave-running`: a checkpointed sandbox is only ever deleted.
pub fn checkpoint_args(state: &Path, id: &str, dst: &Path) -> Vec<String> {
    let mut v = global_args(state);
    v.extend([
        "checkpoint".into(),
        "--compression=none".into(),
        format!("--image-path={}", dst.display()),
        id.to_owned(),
    ]);
    v
}

/// `runsc delete --force`: kills what is left and removes its state.
pub fn delete_args(state: &Path, id: &str) -> Vec<String> {
    let mut v = global_args(state);
    v.extend(["delete".into(), "--force".into(), id.to_owned()]);
    v
}

/// The mount points runsc left in `mountinfo` under `under` (its `null-netns`), deepest first.
pub fn null_netns_mounts(mountinfo: &str, under: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = crate::snapshots::hot::mounts(mountinfo)
        .into_iter()
        .map(|m| m.point)
        .filter(|p| p.starts_with(under) && p.file_name().is_some_and(|n| n == NULL_NETNS))
        .collect();
    v.sort();
    v.dedup();
    v.reverse();
    v
}

/// The `propel-g<n>` netns names in a `/run/netns` listing.
pub fn inner_netns_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    names
        .into_iter()
        .filter(|n| {
            n.strip_prefix(INNER_PREFIX)
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(str::to_owned)
        .collect()
}

/// What a gVisor boot runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GvisorBoot {
    pub runsc: PathBuf,
    /// The read-only root: a server image's root (run mode), or the bare rootfs (a bake).
    pub root: PathBuf,
    /// A bake's unpacked server dir, mounted read-write at `/srv/server`.
    pub server_bind: Option<PathBuf>,
    pub run_mib: u32,
    pub tmp_mib: u32,
}

impl GvisorBoot {
    /// The sandbox that boots `cfg` at `p`.
    #[cfg(unix)]
    pub fn sandbox(&self, p: &crate::vmm::Place<'_>, cfg: &crate::fc::config::BootConfig) -> SandboxSpec {
        SandboxSpec {
            id: p.id.to_owned(),
            dir: p.dir.to_path_buf(),
            root: self.root.clone(),
            server_bind: self.server_bind.clone(),
            mode: cfg.mode,
            vcpus: cfg.vcpus,
            mem_mib: cfg.mem_mib,
            run_mib: self.run_mib,
            tmp_mib: self.tmp_mib,
            slot: p.slot.n,
            cgroup: None,
        }
    }
}

#[cfg(test)]
mod tests;
