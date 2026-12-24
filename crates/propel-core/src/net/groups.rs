//! Network groups (docs/api-v1.md, "Network groups"): the one explicit exception to slot
//! isolation. A group's proxies may open connections to its backends' game port, and nothing
//! else changes: backends still can't reach the proxy or each other, and a non-member can't
//! reach anyone.
//!
//! Each backend gets a stable *service address* `172.16.1.<k>` (its `k`th place among the
//! group's backends, from 1), the address a proxy's `velocity.toml` names, so it is the same in
//! every clone of the proxy's snapshot whatever slot the backend runs in.
//!
//! [`Groups`] is the daemon's registry, the same on every system: which networks there are, who may
//! be in one, and which of them run. It holds networks in memory (a daemon restart forgets
//! them), and the slot each ready instance runs in: [`Groups::attach`] when an instance is ready,
//! [`Groups::detach_slot`] before its slot goes back to the pool. An instance is in one network at
//! most, so every change is one network's: it re-derives the links between that one's proxies and
//! backends that are ready, and brings what is up in line with them. That part differs: [`rules`] on
//! Linux, whose slots have a network namespace each, [`lists`] on macOS, where a VM's own program is
//! its network.

pub mod lists;
pub mod rules;

pub use lists::{Backend, Program};
pub use rules::HOST_CHAIN;

use crate::net::slots::SlotNet;
use crate::setup::Runner;
use crate::{PropelError, Result};
use lists::Lists;
use propel_proto::api::{CreateNetworkRequest, Network, NetworkMember, NetworkRole};
use propel_proto::guest::GAME_PORT;
use rules::{Link, Rules};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard};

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

impl Net {
    fn is_proxy(&self, instance: &str) -> bool {
        let is = |m: &Member| m.role == NetworkRole::Proxy && m.instance == instance;
        self.members.iter().any(is)
    }
}

/// Which networks there are, and which of their members run.
#[derive(Debug, Default)]
struct Registry {
    nets: BTreeMap<String, Net>,
    /// Ready instances and their slots.
    attached: BTreeMap<String, u16>,
}

/// How the links are put up here.
#[derive(Debug)]
enum Ways {
    Rules(Rules),
    Lists(Lists),
}

#[derive(Debug)]
struct State {
    reg: Registry,
    ways: Ways,
}

impl Registry {
    /// The ready backends of proxy `id`: service address, instance and slot. None if it isn't a proxy.
    fn ready_backends(&self, id: &str) -> impl Iterator<Item = (Ipv4Addr, &str, u16)> {
        let net = self.nets.values().find(|n| n.is_proxy(id));
        net.into_iter().flat_map(|n| &n.members).filter_map(|m| {
            let slot = self.attached.get(&m.instance)?;
            Some((service_ip(m.k?), m.instance.as_str(), *slot))
        })
    }

    /// Every link between two ready members, by slot.
    fn links(&self) -> Vec<Link> {
        let mut v = BTreeSet::new();
        for (id, &proxy) in &self.attached {
            v.extend(self.ready_backends(id).map(|(service, _, backend)| Link {
                proxy,
                backend,
                service,
            }));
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
#[derive(Debug)]
pub struct Groups {
    state: Mutex<State>,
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
    /// No networks yet, on slots of `net`: `runner` runs the commands, where links take any.
    pub fn new(net: SlotNet, runner: Arc<dyn Runner + Send + Sync>) -> Groups {
        let ways = if net.plumbed() {
            Ways::Rules(Rules::new(net, runner))
        } else {
            Ways::Lists(Lists::default())
        };
        Groups {
            state: Mutex::new(State {
                reg: Registry::default(),
                ways,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Brings the links that are up in line with the state, in which `net` changed, and returns once they
    /// are. The first failure (each is logged) is returned after everything was tried.
    fn sync(&self, mut st: MutexGuard<'_, State>, net: &Net) -> Result<()> {
        let State { reg, ways } = &mut *st;
        let proxies = match ways {
            Ways::Rules(r) => return r.sync(reg.links()),
            Ways::Lists(l) => l.proxies(net),
        };
        drop(st);
        self.tell(&proxies)
    }

    /// `POST /v1/networks`. `resolve` turns a member's `instance` argument into a running
    /// instance's id. Refused: a bad or taken name, fewer than one proxy and one backend, an
    /// instance twice or already in another network, a backend without a `service` (or two with
    /// one), a proxy with one. The links of members that are ready are up when it returns.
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
        if st.reg.nets.values().any(|n| n.name == req.name) {
            return Err(PropelError::NameConflict {
                name: req.name.clone(),
            });
        }
        for m in &members {
            if let Some(n) = st.reg.network_of(&m.instance) {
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
        let view = st.reg.view(&net);
        st.reg.nets.insert(net.id.clone(), net.clone());
        self.sync(st, &net).inspect_err(|_| {
            // All or nothing: the links that did go up come down again.
            let mut st = self.lock();
            if let Some(net) = st.reg.nets.remove(&net.id) {
                let _ = self.sync(st, &net);
            }
        })?;
        Ok(view)
    }

    /// `GET /v1/networks`, oldest first.
    pub fn list(&self) -> Vec<Network> {
        let st = self.lock();
        st.reg.nets.values().map(|n| st.reg.view(n)).collect()
    }

    /// `GET /v1/networks/{id}`: by id, id prefix or name.
    pub fn get(&self, arg: &str) -> Result<Network> {
        let st = self.lock();
        Ok(st.reg.view(st.reg.find(arg)?))
    }

    /// `DELETE /v1/networks/{id}`: its links come down, and the connections over them end (a failure to
    /// remove a rule is logged and retried on the next change; the network is gone either way).
    pub fn delete(&self, arg: &str) -> Result<Network> {
        let mut st = self.lock();
        let net = st.reg.find(arg)?.clone();
        let view = st.reg.view(&net);
        st.reg.nets.remove(&net.id);
        let _ = self.sync(st, &net);
        Ok(view)
    }

    /// Instance `id` is ready in slot `n`: its group's links go up (failures are logged).
    pub fn attach(&self, id: &str, n: u16) {
        let mut st = self.lock();
        st.reg.attached.retain(|_, s| *s != n);
        st.reg.attached.insert(id.to_owned(), n);
        if let Some(net) = st.reg.network_of(id).cloned() {
            let _ = self.sync(st, &net);
        }
    }

    /// Slot `n` goes back to the pool: whatever instance ran in it no longer does, and its
    /// links come down before anyone else can lease it. `false`: its netns may still hold rules
    /// (a rewrite failed), so the pool must rebuild it before its next lease.
    pub fn detach_slot(&self, n: u16) -> bool {
        let mut st = self.lock();
        let State { reg, ways } = &mut *st;
        let gone = reg.attached.extract_if(.., |_, s| *s == n).last();
        match ways {
            Ways::Rules(r) => {
                if gone.is_some() || r.may_hold(n) {
                    let _ = r.sync(reg.links());
                }
                !r.may_hold(n)
            }
            Ways::Lists(l) => {
                l.forget(n);
                if let Some(net) = gone.and_then(|(id, _)| reg.network_of(&id)).cloned() {
                    let _ = self.sync(st, &net);
                }
                true
            }
        }
    }

    /// Instance `new` replaces `old` (a reset's or a checkpoint's successor), whose VM is about to end or has,
    /// in its network. It is reached once it is ready ([`Groups::attach`]), `old` no more once its VM is gone.
    ///
    /// On Linux `old`'s rules come down here, since `new` gets its slot. On macOS nobody has to be told of
    /// this, and nobody is: whoever replaces an instance holds up every other spawn, and has no time for a
    /// proxy that doesn't answer. Its list has a VM that is gone until it hears of the next one.
    pub fn rename(&self, old: &str, new: &str) {
        let mut st = self.lock();
        let State { reg, ways } = &mut *st;
        let mut members = reg.nets.values_mut().flat_map(|n| &mut n.members);
        let Some(m) = members.find(|m| m.instance == old) else {
            return;
        };
        m.instance = new.to_owned();
        if let Ways::Rules(r) = ways {
            let _ = r.sync(reg.links());
        }
    }

    /// Instance `id` is gone for good (killed, or a successor that never started): it leaves
    /// its network, whose other members stay (with their service addresses).
    pub fn forget(&self, id: &str) {
        let mut st = self.lock();
        st.reg.attached.remove(id);
        let mut nets = st.reg.nets.values_mut();
        let net = nets.find_map(|n| {
            let before = n.members.len();
            n.members.retain(|m| m.instance != id);
            (n.members.len() != before).then(|| n.clone())
        });
        if let Some(net) = net {
            let _ = self.sync(st, &net);
        }
    }

    /// Whether any network exists: an idle-exit daemon stays up while one does (networks live
    /// in memory, so an exit would forget them).
    pub fn is_empty(&self) -> bool {
        self.lock().reg.nets.is_empty()
    }

    /// The network instance `id` is a member of.
    pub fn network_of(&self, id: &str) -> Option<String> {
        self.lock().reg.network_of(id).map(|n| n.name.clone())
    }

    /// A daemon's start or end: no network, no instance, and no rules on the host (a previous
    /// daemon's included).
    pub fn clear(&self) {
        let mut st = self.lock();
        st.reg = Registry::default();
        match &mut st.ways {
            Ways::Rules(r) => r.clear(),
            Ways::Lists(l) => *l = Lists::default(),
        }
    }
}

#[cfg(test)]
mod tests;
