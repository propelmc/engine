//! Network slots (spec §4.3): on macOS a block of ports and nothing more, on Linux one persistent
//! netns per running VM, so every clone keeps the identical guest identity (`172.16.0.2`,
//! `06:00:AC:10:00:02`) and still gets its own address.
//!
//! Slot `n`: netns `propel-s<n>` holding `tap0` (`172.16.0.1/30`) and the veth end `pvn<n>`
//! (`10.201.<n>.2/24`); the host end `pvh<n>` is `10.201.<n>.1/24`. Inbound traffic to
//! `10.201.<n>.2` is DNATed 1:1 to the guest. Egress is the netns default route: `none` has
//! none, `nat` routes via the host end, MASQUERADEd in the netns and again on the host.
//!
//! Isolation: a guest never opens a connection to the host or another slot, whatever its
//! egress. In the netns, `tap0` may not start a connection to the slot range (which holds
//! every host end) or to the netns itself; on the host (installed with the first `nat` slot),
//! `pvh+` may not start a connection to the host (`INPUT`) or into another slot (`FORWARD`).
//! Replies to host-initiated connections — the forwarder's, a direct SLP — pass.
//!
//! Every command goes through [`Runner`], so plans are tested against a recording runner and the
//! real thing runs in CI.

use crate::PropelError;
use crate::setup::Runner;
use propel_proto::egress::NAT_BLOCKED;
use propel_proto::guest::{GAME_PORT, GUEST_GATEWAY, GUEST_IP, GUEST_PREFIX_LEN, LaunchEgress, TAP};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};

/// The `kind` of a slot's `in_use` error: a boot tries the next slot on it.
pub const SLOT_KIND: &str = "slot";

pub const PORT_BASE: u16 = 25600;
/// Host ports a slot has: `i = 0` is the game port, `1..20` the recipe's extra ports.
pub use crate::recipe::PORTS_PER_SLOT;
/// The largest slot count: slot `n` is `10.201.<n>.0/24`, so `n < 256`.
pub const MAX_SLOTS: u16 = 256;
pub const NETNS_DIR: &str = "/run/netns";

/// One `<n>.lock` per slot in use (see [`Slot::lock`]), whatever store its daemon has: a slot is
/// the host's. On macOS it is only a block of ports, which each user's daemons share out among
/// themselves.
pub fn lock_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        std::env::temp_dir().join("propel-slots")
    } else {
        PathBuf::from("/run/propel/slots")
    }
}

const PREFIX: &str = "propel-s";
/// Host chains holding the `nat` egress filter rules, jumped to from the top of `FORWARD` and
/// `INPUT`, so their order is Propel's alone.
pub const FORWARD_CHAIN: &str = "PROPEL-FORWARD";
pub const INPUT_CHAIN: &str = "PROPEL-INPUT";

/// The guest's link in its slot netns: Firecracker's `tap0`, or gVisor's `gv0`, a veth whose
/// peer `eth0` lives in the sandbox's own netns `propel-g<n>` (rebuilt for every sandbox, see
/// [`crate::gvisor`]). Every rule names it, so both get the same DNAT and isolation. On macOS the
/// VM's own program is its network: a slot has no netns, and nothing is run for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GuestLink {
    #[default]
    Tap,
    Veth,
    Inside,
}

impl GuestLink {
    /// The link of `backend`'s guests.
    pub fn of(backend: propel_proto::api::BackendId) -> GuestLink {
        match backend {
            propel_proto::api::BackendId::Firecracker => GuestLink::Tap,
            propel_proto::api::BackendId::Gvisor => GuestLink::Veth,
            propel_proto::api::BackendId::Hvf => GuestLink::Inside,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            GuestLink::Tap => TAP,
            GuestLink::Veth => propel_proto::guest::GVISOR_LINK,
            GuestLink::Inside => "none",
        }
    }
}

/// The slot network: base `10.201.0.0/16`, the host port block and the guest's link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotNet {
    pub base: Ipv4Addr,
    pub port_base: u16,
    pub link: GuestLink,
}

impl Default for SlotNet {
    fn default() -> Self {
        SlotNet {
            base: Ipv4Addr::new(10, 201, 0, 0),
            port_base: PORT_BASE,
            link: GuestLink::default(),
        }
    }
}

impl SlotNet {
    /// Whether a slot has a netns, plumbed with commands.
    pub fn plumbed(&self) -> bool {
        self.link != GuestLink::Inside
    }

    pub fn slot(&self, n: u16) -> Result<Slot, String> {
        if n >= MAX_SLOTS {
            return Err(format!("slot {n} is out of range (0..{MAX_SLOTS})"));
        }
        let last = u32::from(self.port_base) + u32::from(n + 1) * u32::from(PORTS_PER_SLOT) - 1;
        if last > u32::from(u16::MAX) {
            return Err(format!("slot {n}'s ports end at {last}, beyond 65535"));
        }
        Ok(Slot { n, net: *self })
    }

    /// `10.201.0.0/16`: every slot, host ends included.
    pub fn cidr(&self) -> String {
        format!("{}/16", self.base)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub n: u16,
    pub net: SlotNet,
}

pub(super) fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| (*x).to_owned()).collect()
}

/// `-m conntrack [!] --ctstate RELATED,ESTABLISHED`.
fn ct(established: bool) -> Vec<&'static str> {
    let mut v = vec!["-m", "conntrack"];
    if !established {
        v.push("!");
    }
    v.extend(["--ctstate", "RELATED,ESTABLISHED"]);
    v
}

impl Slot {
    pub fn netns(&self) -> String {
        format!("{PREFIX}{}", self.n)
    }

    /// `/run/netns/propel-s<n>`, the bind mount `setns` opens.
    pub fn netns_path(&self) -> PathBuf {
        Path::new(NETNS_DIR).join(self.netns())
    }

    pub fn host_veth(&self) -> String {
        format!("pvh{}", self.n)
    }

    pub fn ns_veth(&self) -> String {
        format!("pvn{}", self.n)
    }

    fn ip(&self, last: u8) -> Ipv4Addr {
        let [a, b, ..] = self.net.base.octets();
        Ipv4Addr::new(a, b, self.n as u8, last)
    }

    /// `10.201.<n>.1`, the host end.
    pub fn host_ip(&self) -> Ipv4Addr {
        self.ip(1)
    }

    /// `10.201.<n>.2`, the `direct` address of the guest.
    pub fn direct_ip(&self) -> Ipv4Addr {
        self.ip(2)
    }

    pub fn direct(&self, guest_port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(self.direct_ip(), guest_port)
    }

    /// `127.0.0.1:<port_base + n·20 + i>`.
    pub fn host_port(&self, i: u16) -> u16 {
        assert!(i < PORTS_PER_SLOT, "port index {i} out of range");
        self.net.port_base + self.n * PORTS_PER_SLOT + i
    }

    /// The first `n` of them: what an instance with so many ports listens on.
    pub fn host_ports(&self, n: usize) -> Vec<u16> {
        (0..PORTS_PER_SLOT).take(n).map(|i| self.host_port(i)).collect()
    }

    /// Why its host ports could not be opened: `in_use` when something else holds one.
    pub(crate) fn cannot_listen(&self, e: &std::io::Error) -> PropelError {
        if e.kind() != std::io::ErrorKind::AddrInUse {
            return PropelError::Internal(format!("forwarder: {e}"));
        }
        PropelError::InUse {
            kind: SLOT_KIND.into(),
            id: self.n.to_string(),
            dependents: vec![format!("whatever holds one of its host ports ({e})")],
        }
    }

    pub fn game(&self) -> (SocketAddrV4, SocketAddrV4) {
        (
            self.direct(GAME_PORT),
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.host_port(0)),
        )
    }

    /// An exclusive, non-blocking `flock` on `<dir>/<n>.lock`, so two boots never share a
    /// slot. The holder writes its pid into the file so a refused boot can name it.
    pub fn lock(&self, dir: &Path) -> crate::Result<SlotLock> {
        let path = dir.join(format!("{}.lock", self.n));
        let Some(held) = crate::fsx::try_lock_file(&path)? else {
            let holder = std::fs::read_to_string(&path).unwrap_or_default();
            let holder = match holder.trim() {
                "" => "another boot".to_owned(),
                pid => format!("pid {pid}"),
            };
            return Err(PropelError::InUse {
                kind: SLOT_KIND.into(),
                id: self.n.to_string(),
                dependents: vec![holder],
            });
        };
        // Informational only; the flock is what holds the slot.
        let _ = std::fs::write(&path, format!("{}\n", std::process::id()));
        Ok(SlotLock { _held: held })
    }

    /// `<rest…>` inside the netns.
    pub(super) fn ns(&self, rest: &[&str]) -> Vec<String> {
        let mut v = s(&["ip", "netns", "exec", &self.netns()]);
        v.extend(s(rest));
        v
    }

    /// `ip <rest…>` inside the netns.
    pub(super) fn ip_ns(&self, rest: &[&str]) -> Vec<String> {
        let mut v = s(&["ip", "-n", &self.netns()]);
        v.extend(s(rest));
        v
    }

    /// `iptables -w <rule…>` inside the netns.
    pub(super) fn ns_iptables(&self, rule: &[&str]) -> Vec<String> {
        let mut v = vec!["iptables", "-w"];
        v.extend(rule);
        self.ns(&v)
    }

    /// The commands that build the slot from nothing (§4.3 table), egress `none`.
    pub fn create_plan(&self) -> Vec<Vec<String>> {
        let (ns, hv, nv) = (self.netns(), self.host_veth(), self.ns_veth());
        let host = format!("{}/24", self.host_ip());
        let direct = format!("{}/24", self.direct_ip());
        let tap = format!("{GUEST_GATEWAY}/{GUEST_PREFIX_LEN}");
        let link = self.net.link.name();
        let guest_net = format!("{}/{GUEST_PREFIX_LEN}", Ipv4Addr::from(u32::from(GUEST_IP) & !3));
        let guest_ip = GUEST_IP.to_string();
        let slots = self.net.cidr();
        let new = ct(false);
        let drop_new = |head: &[&str]| -> Vec<String> {
            let v: Vec<&str> = head.iter().chain(&new).chain(&["-j", "DROP"]).copied().collect();
            self.ns_iptables(&v)
        };
        let mut plan = vec![
            s(&["ip", "netns", "add", &ns]),
            s(&[
                "ip", "link", "add", &hv, "type", "veth", "peer", "name", &nv, "netns", &ns,
            ]),
            s(&["ip", "addr", "add", &host, "dev", &hv]),
            s(&["ip", "link", "set", &hv, "up"]),
            self.ip_ns(&["link", "set", "lo", "up"]),
            self.ip_ns(&["addr", "add", &direct, "dev", &nv]),
            self.ip_ns(&["link", "set", &nv, "up"]),
            self.ns(&["sysctl", "-qw", "net.ipv4.ip_forward=1"]),
            self.ns_iptables(&[
                "-t",
                "nat",
                "-A",
                "PREROUTING",
                "-i",
                &nv,
                "-j",
                "DNAT",
                "--to-destination",
                &guest_ip,
            ]),
            self.ns_iptables(&[
                "-t",
                "nat",
                "-A",
                "POSTROUTING",
                "-s",
                &guest_net,
                "-o",
                &nv,
                "-j",
                "MASQUERADE",
            ]),
            // Isolation: the guest opens nothing in the slot range or on the netns itself.
            drop_new(&["-A", "FORWARD", "-i", link, "-d", &slots]),
            drop_new(&["-A", "INPUT", "-i", link]),
        ];
        // gVisor's `gv0` comes with each sandbox (its peer's netns is rebuilt every time).
        if self.net.link == GuestLink::Tap {
            plan.splice(
                7..7,
                [
                    self.ip_ns(&["tuntap", "add", "dev", TAP, "mode", "tap"]),
                    self.ip_ns(&["addr", "add", &tap, "dev", TAP]),
                    self.ip_ns(&["link", "set", TAP, "up"]),
                ],
            );
        }
        plan
    }

    /// Deleting the netns takes `tap0` (or `gv0`), `pvn<n>` and with it `pvh<n>`, and its
    /// conntrack table.
    pub fn teardown_plan(&self) -> Vec<Vec<String>> {
        vec![
            s(&["ip", "netns", "del", &self.netns()]),
            s(&["ip", "link", "del", &self.host_veth()]),
        ]
    }

    pub fn egress_plan(&self, e: LaunchEgress) -> Vec<Vec<String>> {
        match e {
            LaunchEgress::Nat => {
                vec![self.ip_ns(&["route", "replace", "default", "via", &self.host_ip().to_string()])]
            }
            LaunchEgress::None => vec![self.ip_ns(&["route", "flush", "exact", "0.0.0.0/0"])],
        }
    }

    /// Between leases of a kept slot: forget the previous guest's connections (best effort;
    /// `conntrack` may be absent, and a fresh netns has none). Teardown needs no flush — the
    /// conntrack table goes with the netns.
    pub fn release_plan(&self) -> Vec<Vec<String>> {
        vec![self.ns(&["conntrack", "-F"])]
    }

    pub fn exists(&self) -> bool {
        self.exists_in(Path::new(NETNS_DIR))
    }

    /// Whether its netns is in `netns_dir`; one that needs none has none.
    pub fn exists_in(&self, netns_dir: &Path) -> bool {
        self.net.plumbed() && netns_dir.join(self.netns()).exists()
    }

    /// Whether a VM can be put in it: its netns is in `netns_dir`, if it needs one.
    pub fn is_ready_in(&self, netns_dir: &Path) -> bool {
        !self.net.plumbed() || self.exists_in(netns_dir)
    }
}

/// A held slot lock; dropping it (or the process exiting) releases the slot.
#[derive(Debug)]
pub struct SlotLock {
    _held: crate::fsx::FileLock,
}

/// One host `iptables` rule: `-t <table> <op> <chain> <spec…>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRule {
    pub table: &'static str,
    pub chain: &'static str,
    pub spec: Vec<String>,
}

impl HostRule {
    pub(super) fn new(table: &'static str, chain: &'static str, spec: &[&str]) -> HostRule {
        HostRule {
            table,
            chain,
            spec: s(spec),
        }
    }

    /// `iptables -w -t <table> <op> <chain> <spec…>`.
    pub fn argv(&self, op: &str) -> Vec<String> {
        let mut v = s(&["iptables", "-w", "-t", self.table, op, self.chain]);
        v.extend(self.spec.iter().cloned());
        v
    }
}

/// The host MASQUERADE for `nat` egress: the slot range leaving for anywhere else.
pub fn host_masquerade(net: &SlotNet) -> HostRule {
    let cidr = net.cidr();
    HostRule::new(
        "nat",
        "POSTROUTING",
        &["-s", &cidr, "!", "-d", &cidr, "-j", "MASQUERADE"],
    )
}

/// The host filter chains' contents, in order. `FORWARD`: a network group's connections pass
/// (its own chain, [`crate::net::groups::HOST_CHAIN`]), anything else from one slot to another
/// is dropped (even established: a group's flow ends with its link), replies into a slot pass,
/// anything else into one is dropped (the LAN reaching in), a slot's traffic to a private,
/// link-local or loopback range ([`NAT_BLOCKED`]) is dropped, and the rest of a slot's own
/// traffic out is accepted (a Docker host's `FORWARD` policy is DROP). `INPUT`: a slot opens
/// nothing on the host.
pub fn host_filter_rules() -> Vec<HostRule> {
    let rule = |chain, parts: &[&[&str]]| {
        let v: Vec<&str> = parts.iter().flat_map(|p| p.iter().copied()).collect();
        HostRule::new("filter", chain, &v)
    };
    let v = vec![
        // Network groups' accepts (docs/api-v1.md, network groups), ahead of the drops.
        rule(FORWARD_CHAIN, &[&["-j", crate::net::groups::HOST_CHAIN]]),
        rule(FORWARD_CHAIN, &[&["-i", "pvh+", "-o", "pvh+", "-j", "DROP"]]),
        rule(FORWARD_CHAIN, &[&["-o", "pvh+"], &ct(true), &["-j", "ACCEPT"]]),
        rule(FORWARD_CHAIN, &[&["-o", "pvh+", "-j", "DROP"]]),
    ];
    let mut v = v;
    v.extend(NAT_BLOCKED.map(|(net, len)| {
        let to = format!("{net}/{len}");
        rule(FORWARD_CHAIN, &[&["-i", "pvh+", "-d", &to, "-j", "DROP"]])
    }));
    v.push(rule(FORWARD_CHAIN, &[&["-i", "pvh+", "-j", "ACCEPT"]]));
    v.push(rule(INPUT_CHAIN, &[&["-i", "pvh+"], &ct(false), &["-j", "DROP"]]));
    v
}

/// The jumps from the built-in chains into Propel's.
pub fn host_jumps() -> [HostRule; 2] {
    [
        HostRule::new("filter", "FORWARD", &["-j", FORWARD_CHAIN]),
        HostRule::new("filter", "INPUT", &["-j", INPUT_CHAIN]),
    ]
}

pub(super) fn chain_op(op: &str, chain: &str) -> Vec<String> {
    s(&["iptables", "-w", "-t", "filter", op, chain])
}

pub(super) fn run(r: &dyn Runner, argv: &[String]) -> crate::Result<()> {
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    r.run(&refs)
}

/// Serializes every change to the host's isolation chains within the process.
fn host_nat_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// Builds slots and toggles their egress. Runs nothing where they have no netns
/// ([`SlotNet::plumbed`]): egress is then the VM's own matter.
pub struct SlotManager<'a> {
    pub net: SlotNet,
    pub runner: &'a dyn Runner,
}

impl std::fmt::Debug for SlotManager<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotManager")
            .field("net", &self.net)
            .finish_non_exhaustive()
    }
}

impl SlotManager<'_> {
    /// A clean slot: any leftover (a crashed run) is torn down first, then built from nothing.
    pub fn ensure(&self, slot: &Slot) -> crate::Result<()> {
        if !self.net.plumbed() {
            return Ok(());
        }
        self.teardown(slot);
        for c in slot.create_plan() {
            if let Err(e) = run(self.runner, &c) {
                self.teardown(slot);
                return Err(e);
            }
        }
        Ok(())
    }

    /// Best effort: every step runs even if an earlier one failed (it may be half built).
    pub fn teardown(&self, slot: &Slot) {
        if !self.net.plumbed() {
            return;
        }
        for c in slot.teardown_plan() {
            let _ = run(self.runner, &c);
        }
    }

    pub fn set_egress(&self, slot: &Slot, e: LaunchEgress) -> crate::Result<()> {
        if e == LaunchEgress::Nat {
            self.ensure_host_nat()?;
        }
        self.route_egress(slot, e)
    }

    /// The slot's half of [`SlotManager::set_egress`] alone: its default route. The host side
    /// of `nat` must already be in place ([`SlotManager::ensure_host_nat`]).
    pub fn route_egress(&self, slot: &Slot, e: LaunchEgress) -> crate::Result<()> {
        if !self.net.plumbed() {
            return Ok(());
        }
        for c in slot.egress_plan(e) {
            run(self.runner, &c)?;
        }
        Ok(())
    }

    pub fn release(&self, slot: &Slot) {
        if !self.net.plumbed() {
            return;
        }
        for c in slot.release_plan() {
            let _ = run(self.runner, &c);
        }
    }

    /// The host side of `nat` egress: forwarding on, the MASQUERADE, and the isolation chains.
    /// Idempotent. A chain whose contents aren't all there (a crash mid-build) is flushed and
    /// rebuilt in order; a missing jump goes to the top of its built-in chain.
    pub fn ensure_host_nat(&self) -> crate::Result<()> {
        if !self.net.plumbed() {
            return Ok(());
        }
        // Its check-then-rebuild must not interleave with another caller's (the pool's first
        // `nat` lease and a network group's first rule): a half-rebuilt chain fails open.
        let _one = host_nat_lock();
        run(self.runner, &s(&["sysctl", "-qw", "net.ipv4.ip_forward=1"]))?;
        let masq = host_masquerade(&self.net);
        if run(self.runner, &masq.argv("-C")).is_err() {
            run(self.runner, &masq.argv("-I"))?;
        }
        // The groups' chain is jumped to from `PROPEL-FORWARD`: it must exist first. Its rules
        // are the groups' own (`net::groups`), never flushed here.
        let _ = run(self.runner, &chain_op("-N", crate::net::groups::HOST_CHAIN));
        let rules = host_filter_rules();
        for chain in [FORWARD_CHAIN, INPUT_CHAIN] {
            let mine: Vec<&HostRule> = rules.iter().filter(|r| r.chain == chain).collect();
            if mine.iter().all(|r| run(self.runner, &r.argv("-C")).is_ok()) {
                continue;
            }
            // `-N` fails when the chain exists, which is fine: `-F` then proves it does.
            let _ = run(self.runner, &chain_op("-N", chain));
            run(self.runner, &chain_op("-F", chain))?;
            for r in mine {
                run(self.runner, &r.argv("-A"))?;
            }
        }
        for j in host_jumps() {
            if run(self.runner, &j.argv("-C")).is_err() {
                run(self.runner, &j.argv("-I"))?;
            }
        }
        Ok(())
    }

    /// Removes the host side of `nat` egress (best effort; each rule until `-D` fails, in case
    /// of duplicates).
    pub fn remove_host_nat(&self) {
        if !self.net.plumbed() {
            return;
        }
        let _one = host_nat_lock();
        let delete_all = |r: &HostRule| {
            for _ in 0..8 {
                if run(self.runner, &r.argv("-D")).is_err() {
                    break;
                }
            }
        };
        for j in host_jumps() {
            delete_all(&j);
        }
        for chain in [FORWARD_CHAIN, INPUT_CHAIN, crate::net::groups::HOST_CHAIN] {
            let _ = run(self.runner, &chain_op("-F", chain));
            let _ = run(self.runner, &chain_op("-X", chain));
        }
        delete_all(&host_masquerade(&self.net));
    }

    /// Reconcile: tears down every `propel-s*` netns under `netns_dir` whose slot nobody holds
    /// (a crashed run's); a slot locked in `lock_dir` belongs to a live boot and is left alone.
    pub fn reconcile(&self, netns_dir: &Path, lock_dir: &Path) -> crate::Result<Vec<u16>> {
        let mut gone = Vec::new();
        for n in leftover_slots(netns_dir) {
            let Ok(slot) = self.net.slot(n) else {
                continue;
            };
            let _held = match slot.lock(lock_dir) {
                Ok(l) => l,
                Err(PropelError::InUse { .. }) => continue,
                Err(e) => return Err(e),
            };
            self.teardown(&slot);
            gone.push(n);
        }
        Ok(gone)
    }
}

/// Slot numbers with a `propel-s<n>` netns in `dir`.
pub fn leftover_slots(dir: &Path) -> Vec<u16> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut v: Vec<u16> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix(PREFIX)?.parse().ok())
        .collect();
    v.sort_unstable();
    v
}

#[cfg(test)]
mod tests;
