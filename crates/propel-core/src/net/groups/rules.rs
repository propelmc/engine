//! A group's links on Linux, where each slot has a network namespace: iptables rules and routes. For
//! proxy slot `n` and backend slot `m`:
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
//! [`Rules`] knows what is up. A change rewrites only the netns whose links changed, and the host
//! chain by rule.

use crate::net::slots::{HostRule, Slot, SlotManager, SlotNet};
use crate::setup::Runner;
use crate::{PropelError, Result};
use propel_proto::guest::GAME_PORT;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::Arc;

/// The chain in each proxy netns's `filter` and `nat` tables.
pub const CHAIN: &str = "PROPEL-GROUP";
/// The host chain, jumped to from the top of `PROPEL-FORWARD`.
pub const HOST_CHAIN: &str = "PROPEL-GROUPS";
/// The `proto` of every group route.
pub const ROUTE_PROTO: &str = "201";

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

/// The links that are up, and what put them there.
pub struct Rules {
    net: SlotNet,
    runner: Arc<dyn Runner + Send + Sync>,
    /// The links each slot's netns holds now (slots with none are absent; `None`: unknown, a
    /// rewrite failed).
    netns: BTreeMap<u16, Option<Vec<Link>>>,
    /// The host chain's rules now.
    host: Vec<HostRule>,
    /// The links the last sync put up: one that goes has its connections forgotten.
    live: Vec<Link>,
}

impl std::fmt::Debug for Rules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rules")
            .field("net", &self.net)
            .field("netns", &self.netns)
            .field("live", &self.live)
            .finish_non_exhaustive()
    }
}

impl Rules {
    pub fn new(net: SlotNet, runner: Arc<dyn Runner + Send + Sync>) -> Rules {
        Rules {
            net,
            runner,
            netns: BTreeMap::new(),
            host: Vec::new(),
            live: Vec::new(),
        }
    }

    /// Whether slot `n`'s netns holds rules, or may.
    pub fn touch(&self, n: u16) -> bool {
        self.netns.contains_key(&n)
    }

    /// Brings the rules in line with `links`: each netns whose links changed is rewritten,
    /// the host chain moved rule by rule. The first failure is returned after every step ran
    /// (what failed is retried on the next change: its netns is forgotten, so it is rewritten).
    pub fn sync(&mut self, links: Vec<Link>) -> Result<()> {
        let mut want: BTreeMap<u16, Vec<Link>> = BTreeMap::new();
        for l in &links {
            want.entry(l.proxy).or_default().push(*l);
            want.entry(l.backend).or_default().push(*l);
        }
        let mut first = None;
        let slots: BTreeSet<u16> = want.keys().chain(self.netns.keys()).copied().collect();
        let mgr = GroupManager {
            net: self.net,
            runner: &*self.runner,
        };
        for n in slots {
            let new = want.remove(&n).unwrap_or_default();
            let same = match self.netns.get(&n) {
                None => new.is_empty(),
                Some(Some(old)) => *old == new,
                Some(None) => false,
            };
            if same {
                continue;
            }
            match mgr.sync_netns(n, &new) {
                Ok(()) if new.is_empty() => {
                    self.netns.remove(&n);
                }
                Ok(()) => {
                    self.netns.insert(n, Some(new));
                }
                Err(e) => {
                    crate::logln!("propel-engine serve: network groups: slot {n}: {e}");
                    // Unknown now: the next change rewrites it.
                    self.netns.insert(n, None);
                    first.get_or_insert(e);
                }
            }
        }
        let host: Vec<HostRule> = links
            .iter()
            .filter_map(|l| host_rules(&self.net, l).ok())
            .flatten()
            .collect();
        let (now, r) = mgr.sync_host(&self.host, &host);
        self.host = now;
        if let Err(e) = r {
            crate::logln!("propel-engine serve: network groups: host: {e}");
            first.get_or_insert(e);
        }
        // Only once its rules are down: nothing can bring a forgotten connection back.
        for l in self.live.iter().filter(|l| !links.contains(l)) {
            mgr.unlink(l);
        }
        self.live = links;
        first.map_or(Ok(()), Err)
    }

    /// Nothing is up any more: the host chain is emptied (a previous daemon's rules included), and the
    /// slots' netns are the pool's to rebuild or delete.
    pub fn clear(&mut self) {
        self.netns.clear();
        self.host.clear();
        self.live.clear();
        let mgr = GroupManager {
            net: self.net,
            runner: &*self.runner,
        };
        mgr.flush_host();
    }
}
