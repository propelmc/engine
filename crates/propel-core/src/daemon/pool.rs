//! The daemon's slot pool: the network slots its instances restore in, locked for the daemon's
//! whole life, each with its gate and with its netns built ahead of time. A slot's host ports are
//! open only while an instance has it, and only those it uses.
//!
//! A spawn's admission [`SlotPool::lease`]s a slot: the first free one, built already (a cold
//! one is built on the spot), with its egress route switched only when it differs from the last
//! lease's. Building a slot is ~10 `ip`/`iptables` commands (tens of ms each), so the pool builds
//! every slot in the background at startup ([`SlotPool::warm`]) and keeps them across leases:
//! between two leases a slot only forgets the previous guest's connections (`conntrack -F`).
//! The pool's size is the daemon's instance cap (`propel-engine serve --max-instances`): a spawn
//! that finds every slot leased is `capacity_exhausted`.
//!
//! `reset` keeps an instance's address: it [`SlotPool::reserve`]s the slot for the new instance
//! before it kills the old one, so the slot it frees goes to nobody else — only while the old
//! instance still holds it. A zero-kick reset also drains the [`Reserved::gate`] and hands it
//! off: the old instance's release then leaves the players' reconnects held for the new one
//! (`daemon::handoff`), and a reservation that lapses unused idles a hand-off nobody took.
//!
//! A volume-backed instance with wake-on-join *keeps* its slot ([`LeaseRequest::keep`]) for as
//! long as it lives, VM or not: between its VMs the slot is nobody else's, and once it sleeps
//! its forwarder is the wake-on-join gateway ([`SlotPool::sleep`]); its wakes lease that slot
//! again, so its address never changes. Kept slots don't count against the running cap (the
//! pool's `size`, `--max-instances`): when they leave too few free slots the pool takes more,
//! up to `size + max_asleep` (`--max-asleep` caps the sleeping ones).

use crate::net::forward::{self, Forwarder, Gate, GateHandle, Listener, Sleep};
use crate::net::slots::{MAX_SLOTS, PORTS_PER_SLOT, Slot, SlotLock, SlotManager, SlotNet};
use crate::setup::Runner;
use crate::{PropelError, Result};
use propel_proto::guest::LaunchEgress;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

pub use crate::boot::SlotRelease;

/// How the pool finds and builds its slots.
pub struct PoolConfig {
    pub net: SlotNet,
    /// Slots to hold: the daemon's instance cap (leased slots at once).
    pub size: usize,
    /// Slots asleep instances may keep beyond it.
    pub max_asleep: usize,
    /// Where slot locks live (shared with builds' boots, which skip the pool's slots).
    pub lock_dir: PathBuf,
    /// Where slot netns appear (`/run/netns`): a slot whose netns vanished is rebuilt.
    pub netns_dir: PathBuf,
    /// The forwarders' address (`127.0.0.1`).
    pub bind: Ipv4Addr,
    /// All of a slot's host ports are open as long as the pool has it, for a host that hears of a new
    /// listener only later (Windows, of one in WSL): a server's address works as soon as it is ready.
    pub ports_ahead: bool,
    pub runner: Arc<dyn Runner + Send + Sync>,
}

impl std::fmt::Debug for PoolConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolConfig")
            .field("net", &self.net)
            .field("size", &self.size)
            .field("lock_dir", &self.lock_dir)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Built {
    No,
    Warming,
    Yes,
}

#[derive(Debug)]
struct Entry {
    slot: Slot,
    _lock: SlotLock,
    /// The slot's own, whoever has it (a reset drains it).
    gate: GateHandle,
    /// Its open ports between two VMs of whoever has it. The instance holds them while it is
    /// leased, and an [open](Entry::open) slot has none, but for [`PoolConfig::ports_ahead`].
    forwarder: Option<Forwarder>,
    /// How many ports the forwarder has that is lent to the instance.
    lent: usize,
    /// The ports after those, opened for whom the slot is reserved ([`SlotPool::prepare`]).
    ahead: Vec<Listener>,
    leased: bool,
    /// The instance holding the lease.
    leased_by: Option<String>,
    built: Built,
    /// The egress route the slot has now; `None` when unknown (rebuilt or a switch failed).
    egress: Option<LaunchEgress>,
    /// Only this instance may lease it (a reset keeps its address).
    reserved_for: Option<String>,
    /// The volume-backed instance that keeps it across its VMs (asleep: its gateway).
    kept_by: Option<String>,
}

impl Entry {
    /// Free for any lease.
    fn open(&self) -> bool {
        !self.leased && self.reserved_for.is_none() && self.kept_by.is_none()
    }

    /// Kept by an instance that has no VM in it.
    fn asleep(&self) -> bool {
        !self.leased && self.kept_by.is_some()
    }

    /// Opens the slot's first `ports` host ports, unless they are.
    fn listen(&mut self, cfg: &PoolConfig, ports: usize) -> Result<()> {
        let ports = if cfg.ports_ahead {
            usize::from(PORTS_PER_SLOT)
        } else {
            ports
        };
        let slot = self.slot;
        let opened = match &mut self.forwarder {
            // Players may be held for whoever gets them: what is open stays open.
            Some(f) if f.addrs().len() < ports => {
                let mut more = std::mem::take(&mut self.ahead);
                let mut rest = slot.host_ports(ports);
                rest.drain(..(f.addrs().len() + more.len()).min(ports));
                Listener::open_all(cfg.bind, &rest).and_then(|rest| {
                    more.extend(rest);
                    f.add(more)
                })
            }
            Some(_) => Ok(()),
            None => {
                self.ahead.clear();
                Forwarder::listen(&self.gate, cfg.bind, &slot.host_ports(ports))
                    .map(|f| self.forwarder = Some(f))
            }
        };
        opened.map_err(|e| slot.cannot_listen(&e))
    }

    /// How many of its ports are open, whoever has them.
    fn open_ports(&self) -> usize {
        let own = || self.forwarder.as_ref().map_or(0, |f| f.addrs().len());
        if self.leased { self.lent } else { own() }
    }

    /// After a change that may have left it to nobody: then its ports close, and what they held ends.
    fn settle(&mut self, cfg: &PoolConfig) {
        if self.open() && !cfg.ports_ahead {
            self.forwarder = None;
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    entries: Vec<Entry>,
    closed: bool,
    host_nat: bool,
}

pub struct SlotPool {
    cfg: PoolConfig,
    inner: Mutex<Inner>,
    cv: Condvar,
    on_release: Box<dyn Fn() + Send + Sync>,
    /// Runs before a slot's lease ends (its instance no longer runs in it): network groups take
    /// its links down before anyone else can lease it. `false`: rules of theirs may still be up, so
    /// the slot's netns is torn down (and rebuilt by its next lease).
    before_release: std::sync::OnceLock<Box<dyn Fn(u16) -> bool + Send + Sync>>,
}

impl std::fmt::Debug for SlotPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotPool")
            .field("cfg", &self.cfg)
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

/// What a lease asks for.
#[derive(Debug, Clone, Copy)]
pub struct LeaseRequest<'a> {
    /// A specific slot (a reset's), else the first free one.
    pub want: Option<u16>,
    /// The instance it is for (a reserved slot goes only to its instance, which may lease it
    /// again — a retry — until it drops the [`Reserved`]).
    pub id: &'a str,
    pub egress: LaunchEgress,
    /// The instance keeps the slot after this VM (a volume-backed one with wake-on-join).
    pub keep: bool,
    /// How many host ports it needs, the game port first.
    pub ports: usize,
}

/// A leased slot: netns built, egress set, ports open and the gate idle. Dropped unused, it goes
/// back to the pool.
pub struct Lease {
    pub slot: Slot,
    pool: Arc<SlotPool>,
    index: usize,
    forwarder: Option<Forwarder>,
    release: Option<SlotRelease>,
    /// This lease made its instance keep the slot (dropped unused, it doesn't).
    newly_kept: Option<String>,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease")
            .field("slot", &self.slot.n)
            .finish_non_exhaustive()
    }
}

impl Lease {
    /// The slot, its forwarder, and what hands both back.
    pub fn into_parts(mut self) -> (Slot, Forwarder, SlotRelease) {
        let f = self.forwarder.take().expect("a lease holds its forwarder");
        let r = self.release.take().expect("a lease holds its release");
        (self.slot, f, r)
    }
}

impl Drop for Lease {
    /// Unused: back to the pool without a release notice — the admission that leased it is
    /// the one that failed, and no one else is admitting meanwhile (the gate's turn), so nothing
    /// changed for the waiters.
    fn drop(&mut self) {
        if self.release.take().is_some() {
            if let Some(id) = self.newly_kept.take() {
                let mut g = self.pool.lock();
                let e = &mut g.entries[self.index];
                if e.kept_by.as_deref() == Some(id.as_str()) {
                    e.kept_by = None;
                }
            }
            self.pool.give_back(self.index, self.forwarder.take(), false);
        }
    }
}

/// A slot reserved for one instance; dropped before that instance leased it, the reservation
/// lapses.
#[derive(Debug)]
pub struct Reserved {
    pool: Arc<SlotPool>,
    pub slot: u16,
    /// The slot's gate, as it was when reserved (for a reset to drain).
    pub gate: GateHandle,
    id: String,
}

impl Drop for Reserved {
    /// Lapses: a hand-off its instance never took (it failed, or never started) is idled under
    /// the pool lock, before anyone else can lease the slot and splice the held clients into
    /// another server.
    fn drop(&mut self) {
        let mut g = self.pool.lock();
        if let Some(e) = g.entries.iter_mut().find(|e| e.slot.n == self.slot)
            && e.reserved_for.as_deref() == Some(self.id.as_str())
        {
            e.gate.cancel_hand_off();
            e.reserved_for = None;
            e.ahead.clear();
            e.settle(&self.pool.cfg);
            drop(g);
            self.pool.cv.notify_all();
            (self.pool.on_release)();
        }
    }
}

enum Pick {
    Take(usize),
    /// Take one more slot (kept ones, or ones whose ports are taken, leave too few free).
    Grow,
    Wait,
    Fail(PropelError),
}

/// No slot left: `busy` ones are free, but something else holds their host ports.
fn exhausted(g: &Inner, size: usize, busy: &[u16]) -> PropelError {
    let asleep = g.entries.iter().filter(|e| e.asleep()).count();
    let kept = if asleep == 0 {
        String::new()
    } else {
        format!("; {asleep} more answer for asleep instances (propel-engine serve --max-asleep)")
    };
    PropelError::CapacityExhausted {
        unit: "slots".into(),
        resource: if busy.is_empty() {
            format!(
                "instances: all {size} of this daemon's slots are in use (propel-engine serve --max-instances){kept}"
            )
        } else {
            format!(
                "network slots: something else holds the host ports of the free ones, {busy:?} (propel-engine serve --port-base){kept}"
            )
        },
        need: 1,
        available: 0,
        retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
    }
}

fn shutting_down() -> PropelError {
    PropelError::DaemonUnreachable {
        host: "this daemon".into(),
        message: "it is shutting down".into(),
    }
}

impl SlotPool {
    /// Locks the first `cfg.size` slots that are free: not locked by a build, their game port not
    /// held by anything else. Fewer than `size` when the slot range runs out;
    /// [`SlotPool::size`] says how many.
    pub fn open(cfg: PoolConfig, on_release: Box<dyn Fn() + Send + Sync>) -> Result<Arc<SlotPool>> {
        let mut entries = Vec::new();
        for n in 0..MAX_SLOTS {
            if entries.len() >= cfg.size {
                break;
            }
            if let Some(e) = Self::free_entry(&cfg, n)? {
                entries.push(e);
            }
        }
        Ok(Arc::new(SlotPool {
            cfg,
            inner: Mutex::new(Inner {
                entries,
                ..Inner::default()
            }),
            cv: Condvar::new(),
            on_release,
            before_release: std::sync::OnceLock::new(),
        }))
    }

    /// Slot `n`, locked; `None` when a build has it, or something else its game port. Whether the others
    /// are free turns out when they are opened.
    fn free_entry(cfg: &PoolConfig, n: u16) -> Result<Option<Entry>> {
        let Some(mut e) = Self::entry(cfg, n)? else {
            return Ok(None);
        };
        if !cfg.ports_ahead {
            return Ok(forward::is_free(cfg.bind, e.slot.host_port(0)).then_some(e));
        }
        match e.listen(cfg, 0) {
            Ok(()) => Ok(Some(e)),
            Err(PropelError::InUse { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Slot `n`, locked; `None` when a build has it.
    fn entry(cfg: &PoolConfig, n: u16) -> Result<Option<Entry>> {
        let Ok(slot) = cfg.net.slot(n) else {
            return Ok(None);
        };
        let lock = match slot.lock(&cfg.lock_dir) {
            Ok(l) => l,
            Err(PropelError::InUse { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(Entry {
            slot,
            _lock: lock,
            gate: GateHandle::new(forward::Options::GAME),
            forwarder: None,
            lent: 0,
            ahead: Vec::new(),
            leased: false,
            leased_by: None,
            built: Built::No,
            egress: None,
            reserved_for: None,
            kept_by: None,
        }))
    }

    /// Takes the lowest slot the pool doesn't hold yet (up to `size + max_asleep`, without the `busy`
    /// ones); its index.
    fn grow(&self, g: &mut Inner, busy: usize) -> Result<Option<usize>> {
        if g.entries.len() - busy >= self.cfg.size + self.cfg.max_asleep {
            return Ok(None);
        }
        for n in 0..MAX_SLOTS {
            if g.entries.iter().any(|e| e.slot.n == n) {
                continue;
            }
            if let Some(e) = Self::free_entry(&self.cfg, n)? {
                g.entries.push(e);
                return Ok(Some(g.entries.len() - 1));
            }
        }
        Ok(None)
    }

    /// Sets what runs before each lease ends, with the slot's number (once; later calls are
    /// ignored). It returns whether the slot's netns is clean.
    pub fn before_release(&self, f: Box<dyn Fn(u16) -> bool + Send + Sync>) {
        let _ = self.before_release.set(f);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn mgr(&self) -> SlotManager<'_> {
        SlotManager {
            net: self.cfg.net,
            runner: &*self.cfg.runner,
        }
    }

    /// Slots the pool holds.
    pub fn size(&self) -> usize {
        self.lock().entries.len()
    }

    /// Slots free to lease now.
    pub fn free(&self) -> usize {
        self.lock().entries.iter().filter(|e| e.open()).count()
    }

    /// Slots leased (a VM in each).
    pub fn used(&self) -> usize {
        self.lock().entries.iter().filter(|e| e.leased).count()
    }

    /// Slots kept by instances without a VM.
    pub fn asleep(&self) -> usize {
        self.lock().entries.iter().filter(|e| e.asleep()).count()
    }

    /// The slot numbers the pool holds.
    pub fn slots(&self) -> Vec<u16> {
        self.lock().entries.iter().map(|e| e.slot.n).collect()
    }

    /// Builds every free, cold slot's netns in parallel; leases wait for a slot being built
    /// rather than build it twice. Returns once all are built (run it on a thread of its own).
    pub fn warm(&self) {
        let todo: Vec<(usize, Slot)> = {
            let mut g = self.lock();
            g.entries
                .iter_mut()
                .enumerate()
                .filter(|(_, e)| !e.leased && e.built == Built::No)
                .map(|(i, e)| {
                    e.built = Built::Warming;
                    (i, e.slot)
                })
                .collect()
        };
        std::thread::scope(|s| {
            for (i, slot) in todo {
                s.spawn(move || {
                    let ok = self.mgr().ensure(&slot).is_ok();
                    let mut g = self.lock();
                    let e = &mut g.entries[i];
                    e.built = if ok { Built::Yes } else { Built::No };
                    e.egress = ok.then_some(LaunchEgress::None);
                    drop(g);
                    self.cv.notify_all();
                });
            }
        });
    }

    fn pick(g: &Inner, r: &LeaseRequest<'_>, size: usize, busy: &[u16]) -> Pick {
        let running = g.entries.iter().filter(|e| e.leased).count();
        if let Some(n) = r.want {
            let Some(i) = g.entries.iter().position(|e| e.slot.n == n) else {
                return Pick::Fail(PropelError::InvalidArgument(format!(
                    "slot {n} is not one of this daemon's slots"
                )));
            };
            let e = &g.entries[i];
            let others = |o: &Option<String>| o.as_deref().is_some_and(|o| o != r.id);
            let mine = e.reserved_for.as_deref() == Some(r.id) || e.kept_by.as_deref() == Some(r.id);
            if others(&e.reserved_for) || others(&e.kept_by) || e.leased && !mine {
                return Pick::Fail(PropelError::InUse {
                    kind: crate::net::slots::SLOT_KIND.into(),
                    id: n.to_string(),
                    dependents: vec![
                        e.reserved_for
                            .clone()
                            .or_else(|| e.kept_by.clone())
                            .unwrap_or_else(|| "another instance".into()),
                    ],
                });
            }
            return if e.leased || e.built == Built::Warming {
                Pick::Wait
            } else if running >= size {
                Pick::Fail(exhausted(g, size, &[]))
            } else {
                Pick::Take(i)
            };
        }
        if running >= size {
            return Pick::Fail(exhausted(g, size, &[]));
        }
        let free = |e: &Entry| e.open() && !busy.contains(&e.slot.n);
        let best = g
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| free(e) && e.built != Built::Warming)
            .min_by_key(|(_, e)| (e.built != Built::Yes, e.slot.n));
        match best {
            Some((i, _)) => Pick::Take(i),
            None if g.entries.iter().any(free) => Pick::Wait,
            None => Pick::Grow,
        }
    }

    fn set(&self, i: usize, built: Built, egress: Option<LaunchEgress>) {
        let mut g = self.lock();
        g.entries[i].built = built;
        g.entries[i].egress = egress;
    }

    /// Leases a slot (see the module docs): built, `req.egress` set, its ports open and its gate
    /// idle (or holding a reset's hand-off).
    pub fn lease(self: &Arc<Self>, req: &LeaseRequest<'_>) -> Result<Lease> {
        // Slots whose ports something else opened since the pool took them.
        let mut busy = Vec::new();
        let mut g = self.lock();
        let i = loop {
            if g.closed {
                return Err(shutting_down());
            }
            let i = match Self::pick(&g, req, self.cfg.size, &busy) {
                Pick::Take(i) => i,
                Pick::Grow => match self.grow(&mut g, busy.len())? {
                    Some(i) => i,
                    None => {
                        busy.sort_unstable();
                        return Err(exhausted(&g, self.cfg.size, &busy));
                    }
                },
                Pick::Wait if crate::boot::stop_requested() => {
                    return Err(crate::boot::stopped("while waiting for a network slot"));
                }
                Pick::Wait => {
                    g = self
                        .cv
                        .wait_timeout(g, std::time::Duration::from_millis(50))
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                    continue;
                }
                Pick::Fail(e) => return Err(e),
            };
            let e = &mut g.entries[i];
            match e.listen(&self.cfg, req.ports) {
                Ok(()) => break i,
                Err(PropelError::InUse { .. }) if req.want.is_none() => busy.push(e.slot.n),
                Err(e) => return Err(e),
            }
        };
        let e = &mut g.entries[i];
        e.leased = true;
        e.leased_by = Some(req.id.to_owned());
        let newly_kept = (req.keep && e.kept_by.is_none()).then(|| req.id.to_owned());
        if req.keep {
            e.kept_by = Some(req.id.to_owned());
        }
        let (slot, built, mut egress) = (e.slot, e.built, e.egress);
        let forwarder = e.forwarder.take();
        e.lent = forwarder.as_ref().map_or(0, |f| f.addrs().len());
        drop(g);
        let pool = self.clone();
        let lease = Lease {
            slot,
            pool: self.clone(),
            index: i,
            forwarder,
            release: Some(Box::new(move |f| pool.give_back(i, f, true))),
            newly_kept,
        };
        let mgr = self.mgr();
        if built != Built::Yes || !slot.is_ready_in(&self.cfg.netns_dir) {
            self.set(i, Built::No, None);
            mgr.ensure(&slot)?;
            egress = Some(LaunchEgress::None);
            self.set(i, Built::Yes, egress);
        }
        if egress != Some(req.egress) {
            if req.egress == LaunchEgress::Nat {
                self.ensure_host_nat(&mgr)?;
            }
            self.set(i, Built::Yes, None);
            mgr.route_egress(&slot, req.egress)?;
            self.set(i, Built::Yes, Some(req.egress));
        }
        Ok(lease)
    }

    /// The host side of `nat` egress, once per daemon.
    fn ensure_host_nat(&self, mgr: &SlotManager<'_>) -> Result<()> {
        if self.lock().host_nat {
            return Ok(());
        }
        mgr.ensure_host_nat()?;
        self.lock().host_nat = true;
        Ok(())
    }

    /// A lease ended: the slot forgets its guest's connections and is free again, its ports closed
    /// (or as they are, for whoever it is reserved for or kept by).
    fn give_back(&self, i: usize, f: Option<Forwarder>, notify: bool) {
        let (slot, built) = {
            let g = self.lock();
            (g.entries[i].slot, g.entries[i].built)
        };
        let clean = self.before_release.get().is_none_or(|f| f(slot.n));
        if !clean {
            self.mgr().teardown(&slot);
        } else if built == Built::Yes {
            self.mgr().release(&slot);
        }
        let mut g = self.lock();
        let e = &mut g.entries[i];
        if !clean {
            e.built = Built::No;
            e.egress = None;
        }
        if e.kept_by.is_some() {
            // Its instance decides what comes next ([`SlotPool::sleep`], [`SlotPool::unkeep`]).
            e.gate.release_kept();
        } else {
            // Idle, unless a reset handed its held connections to the slot's next instance.
            e.gate.release();
        }
        e.forwarder = f;
        e.leased = false;
        e.leased_by = None;
        e.settle(&self.cfg);
        drop(g);
        self.cv.notify_all();
        if notify {
            (self.on_release)();
        }
    }

    /// Keeps slot `n` (leased by `from`, an instance about to be killed) for instance `id`
    /// alone. Refused when another reservation holds it, or another instance leased it since
    /// (`from` died, and a spawn took its slot): a reset must never drain someone else's gate.
    pub fn reserve(self: &Arc<Self>, n: u16, id: &str, from: &str) -> Result<Reserved> {
        let mut g = self.lock();
        let e = g.entries.iter_mut().find(|e| e.slot.n == n).ok_or_else(|| {
            PropelError::InvalidArgument(format!("slot {n} is not one of this daemon's slots"))
        })?;
        let holder = match (&e.reserved_for, &e.leased_by) {
            (Some(other), _) => Some(other.clone()),
            (None, Some(by)) if e.leased && by != from => Some(by.clone()),
            _ => None,
        };
        if let Some(other) = holder {
            return Err(PropelError::InUse {
                kind: crate::net::slots::SLOT_KIND.into(),
                id: n.to_string(),
                dependents: vec![other],
            });
        }
        e.reserved_for = Some(id.to_owned());
        Ok(Reserved {
            pool: self.clone(),
            slot: n,
            gate: e.gate.clone(),
            id: id.to_owned(),
        })
    }

    /// Gets for `r`'s instance, while its predecessor still has the slot, what that one didn't need and what may
    /// be refused: host ports for the guest's `ports`, opened now, and the host's side of `egress`.
    pub fn prepare(&self, r: &Reserved, ports: &[u16], egress: LaunchEgress) -> Result<()> {
        if egress == LaunchEgress::Nat {
            self.ensure_host_nat(&self.mgr())?;
        }
        let mut g = self.lock();
        let e = g.entries.iter_mut().find(|e| e.slot.n == r.slot);
        let e = e.expect("a reserved slot is the pool's");
        let open = |(host, guest): (u16, &u16)| {
            Listener::open(SocketAddrV4::new(self.cfg.bind, host)).map_err(|x| match x.kind() {
                std::io::ErrorKind::AddrInUse => PropelError::InUse {
                    kind: "host port".into(),
                    id: host.to_string(),
                    dependents: vec![format!(
                        "another program, and the new snapshot needs it for its port {guest}: stop that program and \
                         reset again (the old server runs on)"
                    )],
                },
                _ => e.slot.cannot_listen(&x),
            })
        };
        let needed = e.slot.host_ports(ports.len()).into_iter().zip(ports);
        e.ahead = needed.skip(e.open_ports()).map(open).collect::<Result<_>>()?;
        Ok(())
    }

    /// Slot `n`'s forwarder becomes `id`'s wake-on-join gateway ([`GateHandle::sleep`]) while
    /// `id` has no VM: `id` must keep it ([`LeaseRequest::keep`], [`SlotPool::adopt`]) and hold no
    /// lease on it. Past `max_asleep` sleeping slots it is refused and the slot let go
    /// ([`SlotPool::unkeep`]). The gateway's address.
    pub fn sleep(&self, n: u16, id: &str, s: Arc<Sleep>) -> Result<String> {
        let mut g = self.lock();
        // Gateways up now: a kept slot whose VM just ended isn't one yet.
        let asleep = g
            .entries
            .iter()
            .filter(|e| e.asleep() && e.slot.n != n && matches!(e.gate.gate(), Gate::Sleeping(_)))
            .count();
        let max = self.cfg.max_asleep;
        let e = g
            .entries
            .iter_mut()
            .find(|e| e.slot.n == n && e.kept_by.as_deref() == Some(id) && !e.leased)
            .ok_or_else(|| PropelError::Internal(format!("slot {n} isn't kept by {id}")))?;
        if asleep >= max {
            e.kept_by = None;
            e.gate.reset_wake_stats();
            e.gate.idle();
            e.settle(&self.cfg);
            drop(g);
            self.cv.notify_all();
            (self.on_release)();
            return Err(PropelError::CapacityExhausted {
                unit: "slots".into(),
                resource: format!("asleep slots: all {max} are kept (propel-engine serve --max-asleep)"),
                need: 1,
                available: 0,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            });
        }
        e.gate.sleep(s);
        Ok(format!("{}:{}", self.cfg.bind, e.slot.host_port(0)))
    }

    /// Instance `id`, which has no VM, keeps slot `n` (again) with its first `ports` host ports
    /// open, whether the pool holds the slot yet or not. `in_use` when another instance has it.
    pub fn adopt(&self, n: u16, id: &str, ports: usize) -> Result<()> {
        let mut g = self.lock();
        let i = match g.entries.iter().position(|e| e.slot.n == n) {
            Some(i) => i,
            None => {
                let e = Self::entry(&self.cfg, n)?.ok_or_else(|| PropelError::InUse {
                    kind: crate::net::slots::SLOT_KIND.into(),
                    id: n.to_string(),
                    dependents: vec!["a build or another process".into()],
                })?;
                g.entries.push(e);
                g.entries.len() - 1
            }
        };
        let e = &mut g.entries[i];
        if !e.open() && e.kept_by.as_deref() != Some(id) {
            return Err(PropelError::InUse {
                kind: crate::net::slots::SLOT_KIND.into(),
                id: n.to_string(),
                dependents: vec![e.leased_by.clone().unwrap_or_else(|| "another instance".into())],
            });
        }
        e.listen(&self.cfg, ports)?;
        e.kept_by = Some(id.to_owned());
        Ok(())
    }

    /// Instance `id` lets slot `n` go (killed, or no gateway): idle and free for any lease once
    /// no VM holds it. A no-op for a slot `id` doesn't keep.
    pub fn unkeep(&self, n: u16, id: &str) {
        let mut g = self.lock();
        let Some(e) = g
            .entries
            .iter_mut()
            .find(|e| e.slot.n == n && e.kept_by.as_deref() == Some(id))
        else {
            return;
        };
        e.kept_by = None;
        e.gate.reset_wake_stats();
        if !e.leased {
            e.gate.idle();
        }
        e.settle(&self.cfg);
        drop(g);
        self.cv.notify_all();
        (self.on_release)();
    }

    /// Slot `n`'s gate while instance `id` keeps it: its wake-on-join counters are `id`'s.
    pub fn kept_gate(&self, n: u16, id: &str) -> Option<GateHandle> {
        self.lock()
            .entries
            .iter()
            .find(|e| e.slot.n == n && e.kept_by.as_deref() == Some(id))
            .map(|e| e.gate.clone())
    }

    /// Slot `n`'s gate, leased or not.
    pub fn gate(&self, n: u16) -> Option<GateHandle> {
        self.lock()
            .entries
            .iter()
            .find(|e| e.slot.n == n)
            .map(|e| e.gate.clone())
    }

    /// Refuses every later lease (shutdown); a lease waiting for a slot fails.
    pub fn close(&self) {
        self.lock().closed = true;
        self.cv.notify_all();
    }

    /// Tears down every slot not leased and closes its ports (the last step of a shutdown,
    /// once every instance is gone). The slot locks go with the pool.
    pub fn teardown(&self) {
        let free: Vec<(Slot, Built, Option<Forwarder>)> = {
            let mut g = self.lock();
            g.closed = true;
            g.entries
                .iter_mut()
                .filter(|e| !e.leased)
                .map(|e| {
                    let built = std::mem::replace(&mut e.built, Built::No);
                    e.leased = true;
                    (e.slot, built, e.forwarder.take())
                })
                .collect()
        };
        let mgr = self.mgr();
        for (slot, built, f) in free {
            drop(f);
            if built != Built::No || slot.exists_in(&self.cfg.netns_dir) {
                mgr.teardown(&slot);
            }
        }
        self.cv.notify_all();
    }
}

#[cfg(test)]
pub(super) mod tests;
