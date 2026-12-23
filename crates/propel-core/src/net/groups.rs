//! Network groups (docs/api-v1.md, "Network groups"): the one explicit exception to slot
//! isolation. A group's proxies may open connections to its backends' game port, and nothing
//! else changes: backends still can't reach the proxy or each other, and a non-member can't
//! reach anyone.
//!
//! Each backend gets a stable *service address* `172.16.1.<k>` (its `k`th place among the
//! group's backends, from 1), the address a proxy's `velocity.toml` names, so it is the same in
//! every clone of the proxy's snapshot whatever slot the backend runs in. The rules, for proxy
//! slot `n` and backend slot `m`:
//!
//! - proxy netns: `nat PREROUTING -i tap0` jumps to [`CHAIN`], which DNATs
//!   `172.16.1.<k>:25565` to `10.201.<m>.2:25565`; `filter FORWARD -i tap0` jumps to its
//!   [`CHAIN`], which accepts exactly those DNATed connections ahead of the slot-range drop; a
//!   route to `10.201.<m>.2` via the host end (a slot with egress `none` has no default route);
//! - backend netns: the return route to `10.201.<n>.2` via its host end;
//! - host: [`HOST_CHAIN`], jumped to from the top of `PROPEL-FORWARD`, accepts from `pvh<n>` to
//!   `pvh<m>` the proxy's connections (`10.201.<n>.2` → `10.201.<m>.2:25565`, NEW or ESTABLISHED)
//!   and their replies (ESTABLISHED). Every other packet between two slots is dropped right after
//!   the jump, so a connection lives only as long as its link: once the rules are gone, even an
//!   established flow stops (and its conntrack entries are deleted, best effort).
//!
//! Group routes carry `proto` [`ROUTE_PROTO`], so a slot's are flushed in one command.
//!
//! [`Groups`] is the daemon's registry. It holds networks in memory (a daemon restart forgets
//! them, and its start flushes [`HOST_CHAIN`]), and the slot each ready instance runs in:
//! [`Groups::attach`] when an instance is ready, [`Groups::detach_slot`] before its slot goes
//! back to the pool. Every change re-derives the rules and rewrites only the netns whose rules
//! changed, and the host chain by rule.

use crate::net::slots::{HostRule, Slot, SlotManager, SlotNet};
use crate::setup::Runner;
use crate::{PropelError, Result};
use propel_proto::api::{CreateNetworkRequest, Network, NetworkMember, NetworkRole};
use propel_proto::guest::GAME_PORT;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard};

/// The chain in each proxy netns's `filter` and `nat` tables.
pub const CHAIN: &str = "PROPEL-GROUP";
/// The host chain, jumped to from the top of `PROPEL-FORWARD`.
pub const HOST_CHAIN: &str = "PROPEL-GROUPS";
/// The `proto` of every group route.
pub const ROUTE_PROTO: &str = "201";
/// Service addresses: `172.16.1.0/24`.
pub const SERVICE_NET: Ipv4Addr = Ipv4Addr::new(172, 16, 1, 0);
/// The largest number of backends a group can have (`172.16.1.1` … `.254`).
pub const MAX_BACKENDS: usize = 254;
/// Network ids: `net_<ULID>`.
pub const ID_PREFIX: &str = "net_";

/// Backend `k`'s service address (`k` from 1).
pub fn service_ip(k: u8) -> Ipv4Addr {
    let [a, b, c, _] = SERVICE_NET.octets();
    Ipv4Addr::new(a, b, c, k)
}

/// One proxy → backend path, by slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Link {
    pub proxy: u16,
    pub backend: u16,
    pub service: Ipv4Addr,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| (*x).to_owned()).collect()
}

fn run(r: &dyn Runner, argv: &[String]) -> Result<()> {
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    r.run(&refs)
}

fn ns_iptables(slot: &Slot, table: &str, rest: &[&str]) -> Vec<String> {
    let mut v = s(&[
        "ip",
        "netns",
        "exec",
        &slot.netns(),
        "iptables",
        "-w",
        "-t",
        table,
    ]);
    v.extend(s(rest));
    v
}

fn ns_route(slot: &Slot, rest: &[&str]) -> Vec<String> {
    let mut v = s(&["ip", "-n", &slot.netns(), "route"]);
    v.extend(s(rest));
    v
}

/// The host rules for `l`: the proxy's connections to the backend's game port, interface-bound
/// and from the proxy slot's own address alone (what its netns masquerades to), then their
/// replies. Nothing else passes between the two slots ([`crate::net::slots::host_filter_rules`]).
pub fn host_rules(net: &SlotNet, l: &Link) -> Result<[HostRule; 2]> {
    let (p, b) = (slot(net, l.proxy)?, slot(net, l.backend)?);
    let (pa, ba) = (format!("{}/32", p.direct_ip()), format!("{}/32", b.direct_ip()));
    let (pv, bv) = (p.host_veth(), b.host_veth());
    let port = GAME_PORT.to_string();
    let rule = |spec: &[&str]| HostRule {
        table: "filter",
        chain: HOST_CHAIN,
        spec: s(spec),
    };
    Ok([
        rule(&[
            "-i",
            &pv,
            "-o",
            &bv,
            "-s",
            &pa,
            "-d",
            &ba,
            "-p",
            "tcp",
            "--dport",
            &port,
            "-m",
            "conntrack",
            "--ctstate",
            "NEW,ESTABLISHED",
            "-j",
            "ACCEPT",
        ]),
        rule(&[
            "-i",
            &bv,
            "-o",
            &pv,
            "-s",
            &ba,
            "-d",
            &pa,
            "-p",
            "tcp",
            "--sport",
            &port,
            "-m",
            "conntrack",
            "--ctstate",
            "ESTABLISHED",
            "-j",
            "ACCEPT",
        ]),
    ])
}

/// What forgets `l`'s connections once its rules are gone (best effort: `conntrack` may be
/// absent, and it fails when nothing matched): the host's, the proxy netns's (by service address
/// and backend) and the backend netns's (from the proxy).
pub fn unlink_plan(net: &SlotNet, l: &Link) -> Result<Vec<Vec<String>>> {
    let (p, b) = (slot(net, l.proxy)?, slot(net, l.backend)?);
    let (pa, ba) = (p.direct_ip().to_string(), b.direct_ip().to_string());
    let port = GAME_PORT.to_string();
    let ct = |ns: Option<&Slot>, rest: &[&str]| {
        let mut v = match ns {
            Some(x) => s(&["ip", "netns", "exec", &x.netns()]),
            None => vec![],
        };
        v.extend(s(&["conntrack", "-D", "-p", "tcp"]));
        v.extend(s(rest));
        v
    };
    Ok(vec![
        ct(None, &["-s", &pa, "-d", &ba, "--dport", &port]),
        ct(
            Some(&p),
            &["-d", &l.service.to_string(), "--dport", &port, "-r", &ba],
        ),
        ct(Some(&b), &["-s", &pa, "--dport", &port]),
    ])
}

fn slot(net: &SlotNet, n: u16) -> Result<Slot> {
    net.slot(n).map_err(PropelError::Internal)
}

/// What a slot's netns holds for its groups: the commands that rewrite it from any state.
/// `links` are the slot's own (it is their proxy or their backend).
pub fn netns_plan(net: &SlotNet, n: u16, links: &[Link]) -> Result<Vec<Vec<String>>> {
    let me = slot(net, n)?;
    let port = GAME_PORT.to_string();
    let mut v = vec![
        ns_iptables(&me, "nat", &["-F", CHAIN]),
        ns_iptables(&me, "filter", &["-F", CHAIN]),
        ns_route(&me, &["flush", "proto", ROUTE_PROTO]),
    ];
    for l in links {
        if l.proxy == n {
            let b = slot(net, l.backend)?;
            let to = format!("{}:{port}", b.direct_ip());
            let svc = format!("{}/32", l.service);
            let dst = format!("{}/32", b.direct_ip());
            v.push(ns_iptables(
                &me,
                "nat",
                &[
                    "-A",
                    CHAIN,
                    "-d",
                    &svc,
                    "-p",
                    "tcp",
                    "--dport",
                    &port,
                    "-j",
                    "DNAT",
                    "--to-destination",
                    &to,
                ],
            ));
            v.push(ns_iptables(
                &me,
                "filter",
                &[
                    "-A",
                    CHAIN,
                    "-d",
                    &dst,
                    "-p",
                    "tcp",
                    "--dport",
                    &port,
                    "-m",
                    "conntrack",
                    "--ctstate",
                    "DNAT",
                    "--ctorigdst",
                    &svc,
                    "-j",
                    "ACCEPT",
                ],
            ));
            v.push(ns_route(
                &me,
                &[
                    "replace",
                    &dst,
                    "via",
                    &me.host_ip().to_string(),
                    "proto",
                    ROUTE_PROTO,
                ],
            ));
        } else if l.backend == n {
            let p = slot(net, l.proxy)?;
            let back = format!("{}/32", p.direct_ip());
            v.push(ns_route(
                &me,
                &[
                    "replace",
                    &back,
                    "via",
                    &me.host_ip().to_string(),
                    "proto",
                    ROUTE_PROTO,
                ],
            ));
        }
    }
    Ok(v)
}

/// The jumps into a proxy netns's chains: `(table, built-in chain)`.
const JUMPS: [(&str, &str); 2] = [("nat", "PREROUTING"), ("filter", "FORWARD")];

/// Applies group rules through a [`Runner`].
pub struct GroupManager<'a> {
    pub net: SlotNet,
    pub runner: &'a dyn Runner,
}

impl std::fmt::Debug for GroupManager<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GroupManager")
            .field("net", &self.net)
            .finish_non_exhaustive()
    }
}

impl GroupManager<'_> {
    /// Rewrites slot `n`'s netns for `links` (its own). A slot that is some link's proxy gets
    /// its chains and their jumps first (kept once made: empty, they match nothing); flushing
    /// a chain that was never made is fine on a slot that is no proxy.
    pub fn sync_netns(&self, n: u16, links: &[Link]) -> Result<()> {
        let me = slot(&self.net, n)?;
        let proxy = links.iter().any(|l| l.proxy == n);
        if proxy {
            for (table, builtin) in JUMPS {
                // `-N` fails when the chain exists, which is fine.
                let _ = run(self.runner, &ns_iptables(&me, table, &["-N", CHAIN]));
                let link = self.net.link.name();
                let jump = |op| ns_iptables(&me, table, &[op, builtin, "-i", link, "-j", CHAIN]);
                // `-I` puts it first: ahead of the slot-range drop.
                if run(self.runner, &jump("-C")).is_err() {
                    run(self.runner, &jump("-I"))?;
                }
            }
        }
        for (i, c) in netns_plan(&self.net, n, links)?.iter().enumerate() {
            let r = run(self.runner, c);
            // The two flushes (0, 1) fail on a netns that never was a proxy: fine when its chain
            // indeed isn't there, an error when it is (a former proxy's rules would stay up).
            if i < 2 && !proxy && r.is_err() {
                let table = JUMPS[i].0;
                if run(self.runner, &ns_iptables(&me, table, &["-S", CHAIN])).is_err() {
                    continue;
                }
            }
            r?;
        }
        Ok(())
    }

    /// Moves the host chain from `old` rules to `new`: removed ones deleted, added ones
    /// appended. With rules to add, the host's isolation chains are made sure of first.
    /// Returns the rules the chain holds now, as far as is known: a rule whose `-D` failed and
    /// that `-C` still finds stays listed (logged; the next change retries it), and an added
    /// one only once its `-A` worked. The error is the first `ensure_host_nat` or `-A` failure.
    pub fn sync_host(&self, old: &[HostRule], new: &[HostRule]) -> (Vec<HostRule>, Result<()>) {
        let mut now: Vec<HostRule> = old.iter().filter(|r| new.contains(r)).cloned().collect();
        for r in old.iter().filter(|r| !new.contains(r)) {
            if let Err(e) = run(self.runner, &r.argv("-D"))
                && run(self.runner, &r.argv("-C")).is_ok()
            {
                crate::logln!("propel-engine serve: network groups: host rule stays up: {e}");
                now.push(r.clone());
            }
        }
        let added: Vec<&HostRule> = new.iter().filter(|r| !old.contains(r)).collect();
        if !added.is_empty() {
            let host = SlotManager {
                net: self.net,
                runner: self.runner,
            };
            if let Err(e) = host.ensure_host_nat() {
                return (now, Err(e));
            }
        }
        for r in added {
            if let Err(e) = run(self.runner, &r.argv("-A")) {
                return (now, Err(e));
            }
            now.push(r.clone());
        }
        (now, Ok(()))
    }

    /// Forgets `l`'s connections (best effort, see [`unlink_plan`]).
    pub fn unlink(&self, l: &Link) {
        for c in unlink_plan(&self.net, l).unwrap_or_default() {
            let _ = run(self.runner, &c);
        }
    }

    /// Empties the host chain (best effort): a daemon's start and end.
    pub fn flush_host(&self) {
        let _ = run(
            self.runner,
            &s(&["iptables", "-w", "-t", "filter", "-F", HOST_CHAIN]),
        );
    }
}

// ---- the registry ------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Member {
    instance: String,
    role: NetworkRole,
    service: Option<String>,
    /// A backend's place: its service address `172.16.1.<k>`.
    k: Option<u8>,
}

#[derive(Debug, Clone)]
struct Net {
    id: String,
    name: String,
    members: Vec<Member>,
    created_at: String,
}

#[derive(Debug, Default)]
struct State {
    nets: BTreeMap<String, Net>,
    /// Ready instances and their slots.
    attached: BTreeMap<String, u16>,
    /// The links each slot's netns holds now (slots with none are absent; `None`: unknown, a
    /// rewrite failed).
    netns: BTreeMap<u16, Option<Vec<Link>>>,
    /// The host chain's rules now.
    host: Vec<HostRule>,
    /// The links the last sync put up: one that goes has its connections forgotten.
    live: Vec<Link>,
}

impl State {
    fn links(&self) -> Vec<Link> {
        let mut v = BTreeSet::new();
        for net in self.nets.values() {
            let at = |m: &Member| self.attached.get(&m.instance).copied();
            for p in net.members.iter().filter(|m| m.role == NetworkRole::Proxy) {
                let Some(pn) = at(p) else { continue };
                for b in net.members.iter().filter(|m| m.role == NetworkRole::Backend) {
                    if let (Some(bn), Some(k)) = (at(b), b.k) {
                        v.insert(Link {
                            proxy: pn,
                            backend: bn,
                            service: service_ip(k),
                        });
                    }
                }
            }
        }
        v.into_iter().collect()
    }

    fn view(&self, n: &Net) -> Network {
        Network {
            id: n.id.clone(),
            name: n.name.clone(),
            members: n
                .members
                .iter()
                .map(|m| NetworkMember {
                    instance: m.instance.clone(),
                    role: m.role,
                    service: m.service.clone(),
                    address: m.k.map(|k| format!("{}:{GAME_PORT}", service_ip(k))),
                    slot: self.attached.get(&m.instance).map(|&n| u32::from(n)),
                })
                .collect(),
            created_at: n.created_at.clone(),
        }
    }

    fn find(&self, arg: &str) -> Result<&Net> {
        if let Some(n) = self.nets.get(arg) {
            return Ok(n);
        }
        if let Some(n) = self.nets.values().find(|n| n.name == arg) {
            return Ok(n);
        }
        let by_prefix: Vec<&Net> = if arg.len() >= ID_PREFIX.len() + 4 && arg.starts_with(ID_PREFIX) {
            let a = arg.to_ascii_uppercase();
            self.nets
                .values()
                .filter(|n| n.id.to_ascii_uppercase().starts_with(&a))
                .collect()
        } else {
            vec![]
        };
        match by_prefix.as_slice() {
            [n] => Ok(n),
            [] => Err(PropelError::NotFound {
                kind: "network".into(),
                id: arg.into(),
            }),
            many => Err(PropelError::InvalidArgument(format!(
                "network {arg:?} is ambiguous: {}",
                many.iter().map(|n| n.id.as_str()).collect::<Vec<_>>().join(", ")
            ))),
        }
    }

    fn network_of(&self, instance: &str) -> Option<&Net> {
        self.nets
            .values()
            .find(|n| n.members.iter().any(|m| m.instance == instance))
    }
}

/// The daemon's network groups (see the module docs).
pub struct Groups {
    net: SlotNet,
    runner: Arc<dyn Runner + Send + Sync>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Groups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Groups")
            .field("net", &self.net)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// A network or service name: [`crate::recipe::validate_name`], and not `net_…` for a network.
fn check_name(what: &str, n: &str) -> Result<()> {
    crate::recipe::validate_name(n).map_err(|e| PropelError::InvalidArgument(format!("{what} {e}")))?;
    if what == "network name" && n.starts_with(ID_PREFIX) {
        return Err(PropelError::InvalidArgument(format!(
            "network name {n:?} must not start with `{ID_PREFIX}` (network ids do)"
        )));
    }
    Ok(())
}

impl Groups {
    pub fn new(net: SlotNet, runner: Arc<dyn Runner + Send + Sync>) -> Groups {
        Groups {
            net,
            runner,
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn mgr(&self) -> GroupManager<'_> {
        GroupManager {
            net: self.net,
            runner: &*self.runner,
        }
    }

    /// Brings the rules in line with the state: each netns whose links changed is rewritten,
    /// the host chain moved rule by rule. The first failure is returned after every step ran
    /// (what failed is retried on the next change: its netns is forgotten, so it is rewritten).
    fn sync(&self, st: &mut State) -> Result<()> {
        let links = st.links();
        let mut want: BTreeMap<u16, Vec<Link>> = BTreeMap::new();
        for l in &links {
            want.entry(l.proxy).or_default().push(*l);
            want.entry(l.backend).or_default().push(*l);
        }
        let mut first = None;
        let slots: BTreeSet<u16> = want.keys().chain(st.netns.keys()).copied().collect();
        let mgr = self.mgr();
        for n in slots {
            let new = want.remove(&n).unwrap_or_default();
            let same = match st.netns.get(&n) {
                None => new.is_empty(),
                Some(Some(old)) => *old == new,
                Some(None) => false,
            };
            if same {
                continue;
            }
            match mgr.sync_netns(n, &new) {
                Ok(()) if new.is_empty() => {
                    st.netns.remove(&n);
                }
                Ok(()) => {
                    st.netns.insert(n, Some(new));
                }
                Err(e) => {
                    crate::logln!("propel-engine serve: network groups: slot {n}: {e}");
                    // Unknown now: the next change rewrites it.
                    st.netns.insert(n, None);
                    first.get_or_insert(e);
                }
            }
        }
        let host: Vec<HostRule> = links
            .iter()
            .filter_map(|l| host_rules(&self.net, l).ok())
            .flatten()
            .collect();
        let (now, r) = mgr.sync_host(&st.host, &host);
        st.host = now;
        if let Err(e) = r {
            crate::logln!("propel-engine serve: network groups: host: {e}");
            first.get_or_insert(e);
        }
        // Only once its rules are down: nothing can bring a forgotten connection back.
        for l in st.live.iter().filter(|l| !links.contains(l)) {
            mgr.unlink(l);
        }
        st.live = links;
        first.map_or(Ok(()), Err)
    }

    /// `POST /v1/networks`. `resolve` turns a member's `instance` argument into a running
    /// instance's id. Refused: a bad or taken name, fewer than one proxy and one backend, an
    /// instance twice or already in another network, a backend without a `service` (or two with
    /// one), a proxy with one. The rules of members that are ready go up before it returns. Asked
    /// only where instances have a network namespace each (`features::NETWORKS`).
    pub fn create(
        &self,
        req: &CreateNetworkRequest,
        resolve: &dyn Fn(&str) -> Result<String>,
    ) -> Result<Network> {
        check_name("network name", &req.name)?;
        let count = |r| req.members.iter().filter(|m| m.role == r).count();
        let backends = count(NetworkRole::Backend);
        if count(NetworkRole::Proxy) == 0 || backends == 0 {
            return Err(PropelError::InvalidArgument(
                "a network needs at least one proxy and one backend member".into(),
            ));
        }
        if backends > MAX_BACKENDS {
            return Err(PropelError::InvalidArgument(format!(
                "a network has at most {MAX_BACKENDS} backends (172.16.1.1–254), not {backends}"
            )));
        }
        let mut members: Vec<Member> = Vec::new();
        let mut k = 0u8;
        for m in &req.members {
            let id = resolve(&m.instance)?;
            if members.iter().any(|x| x.instance == id) {
                return Err(PropelError::InvalidArgument(format!(
                    "instance {id} is in the network twice"
                )));
            }
            let k = match (m.role, &m.service) {
                (NetworkRole::Backend, Some(svc)) => {
                    check_name("service name", svc)?;
                    if members.iter().any(|x| x.service.as_ref() == Some(svc)) {
                        return Err(PropelError::InvalidArgument(format!(
                            "service {svc:?} is named twice"
                        )));
                    }
                    k += 1;
                    Some(k)
                }
                (NetworkRole::Backend, None) => {
                    return Err(PropelError::InvalidArgument(format!(
                        "backend {} needs a `service` (its name in the network, like \"lobby\")",
                        m.instance
                    )));
                }
                (NetworkRole::Proxy, Some(_)) => {
                    return Err(PropelError::InvalidArgument(format!(
                        "proxy {} takes no `service` (only backends are reached)",
                        m.instance
                    )));
                }
                (NetworkRole::Proxy, None) => None,
            };
            members.push(Member {
                instance: id,
                role: m.role,
                service: m.service.clone(),
                k,
            });
        }
        let mut st = self.lock();
        if st.nets.values().any(|n| n.name == req.name) {
            return Err(PropelError::NameConflict {
                name: req.name.clone(),
            });
        }
        for m in &members {
            if let Some(n) = st.network_of(&m.instance) {
                return Err(PropelError::InUse {
                    kind: "instance".into(),
                    id: m.instance.clone(),
                    dependents: vec![format!("network {}", n.name)],
                });
            }
        }
        let net = Net {
            id: crate::store::new_id(ID_PREFIX),
            name: req.name.clone(),
            members,
            created_at: jiff::Timestamp::now().to_string(),
        };
        let id = net.id.clone();
        st.nets.insert(id.clone(), net);
        if let Err(e) = self.sync(&mut st) {
            // All or nothing: the rules that did go up come down again.
            st.nets.remove(&id);
            let _ = self.sync(&mut st);
            return Err(e);
        }
        Ok(st.view(&st.nets[&id]))
    }

    /// `GET /v1/networks`, oldest first.
    pub fn list(&self) -> Vec<Network> {
        let st = self.lock();
        st.nets.values().map(|n| st.view(n)).collect()
    }

    /// `GET /v1/networks/{id}`: by id, id prefix or name.
    pub fn get(&self, arg: &str) -> Result<Network> {
        let st = self.lock();
        let n = st.find(arg)?;
        Ok(st.view(n))
    }

    /// `DELETE /v1/networks/{id}`: its rules come down (a failure to remove one is logged and
    /// retried on the next change; the network is gone either way).
    pub fn delete(&self, arg: &str) -> Result<Network> {
        let mut st = self.lock();
        let id = st.find(arg)?.id.clone();
        let view = st.view(&st.nets[&id]);
        st.nets.remove(&id);
        let _ = self.sync(&mut st);
        Ok(view)
    }

    /// Instance `id` is ready in slot `n`: its group's rules go up (failures are logged).
    pub fn attach(&self, id: &str, n: u16) {
        let mut st = self.lock();
        st.attached.retain(|_, s| *s != n);
        st.attached.insert(id.to_owned(), n);
        if st.network_of(id).is_some() {
            let _ = self.sync(&mut st);
        }
    }

    /// Slot `n` goes back to the pool: whatever instance ran in it no longer does, and its
    /// rules come down before anyone else can lease it. `false`: its netns may still hold some
    /// (a rewrite failed), so the pool must rebuild it before its next lease.
    pub fn detach_slot(&self, n: u16) -> bool {
        let mut st = self.lock();
        let before = st.attached.len();
        st.attached.retain(|_, s| *s != n);
        if st.attached.len() != before || st.netns.contains_key(&n) {
            let _ = self.sync(&mut st);
        }
        !st.netns.contains_key(&n)
    }

    /// Instance `new` replaces `old` (a reset's or a checkpoint's successor) in its network.
    pub fn rename(&self, old: &str, new: &str) {
        let mut st = self.lock();
        let mut hit = false;
        for n in st.nets.values_mut() {
            for m in n.members.iter_mut().filter(|m| m.instance == old) {
                m.instance = new.to_owned();
                hit = true;
            }
        }
        if hit {
            let _ = self.sync(&mut st);
        }
    }

    /// Instance `id` is gone for good (killed, or a successor that never started): it leaves
    /// its network, whose other members stay (with their service addresses).
    pub fn forget(&self, id: &str) {
        let mut st = self.lock();
        st.attached.remove(id);
        let mut hit = false;
        for n in st.nets.values_mut() {
            let before = n.members.len();
            n.members.retain(|m| m.instance != id);
            hit |= n.members.len() != before;
        }
        if hit {
            let _ = self.sync(&mut st);
        }
    }

    /// Whether any network exists: an idle-exit daemon stays up while one does (networks live
    /// in memory, so an exit would forget them).
    pub fn is_empty(&self) -> bool {
        self.lock().nets.is_empty()
    }

    /// The network instance `id` is a member of.
    pub fn network_of(&self, id: &str) -> Option<String> {
        self.lock().network_of(id).map(|n| n.name.clone())
    }

    /// A daemon's start or end: no network, and an empty host chain (a previous daemon's rules
    /// included). Slot netns are rebuilt or deleted by the pool.
    pub fn clear(&self) {
        let mut st = self.lock();
        *st = State::default();
        if self.net.plumbed() {
            self.mgr().flush_host();
        }
    }
}

#[cfg(test)]
mod tests;
