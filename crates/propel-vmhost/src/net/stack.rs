//! The gateway itself: smoltcp on the guest's side, sockets of the host on the other.

use super::card::{Link, Order, Shared};
use super::flow::{Far, Flow, dial, set, socket};
use super::frame::{ETHERNET, GATEWAY, Key, LARGEST_DATAGRAM, MTU, Wants, datagram, introduction, wants};
use super::{ANSWER, Setup, WAITING};
use crate::wire::Backend;
use crate::{lock, ready};
use propel_proto::guest::{GAME_PORT, GUEST_GATEWAY, GUEST_IP, GUEST_PREFIX_LEN};
use smoltcp::iface::{Config, Interface, PollIngressSingleResult, SocketSet};
use smoltcp::phy::{self, Checksum, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as At;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpListenEndpoint};
use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// The most clients of this machine, clients through another VM (a proxy's players), connections of the
/// guest and UDP flows, each.
pub const FLOWS: usize = 512;
/// A UDP flow that is silent for this long is over.
const UDP_IDLE: Duration = Duration::from_secs(60);
/// The gateway's ports for clients: the first, and how many (a power of two).
const CLIENT_PORTS: (u16, u16) = (49152, 16384);

/// The stack's end of the cable.
#[derive(Debug, Default)]
pub struct Cable {
    pub rx: VecDeque<Vec<u8>>,
    pub tx: Vec<Vec<u8>>,
    /// How many frames `tx` may hold: what the card takes.
    pub room: usize,
}

impl Cable {
    fn has_room(&self) -> bool {
        self.tx.len() < self.room
    }
}

pub struct Rx(Vec<u8>);
pub struct Tx<'a>(&'a mut Vec<Vec<u8>>);

impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0; len];
        let r = f(&mut b);
        self.0.push(b);
        r
    }
}

impl phy::Device for Cable {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: At) -> Option<(Rx, Tx<'_>)> {
        if !self.has_room() {
            return None; // an answer may need it
        }
        self.rx.pop_front().map(|f| (Rx(f), Tx(&mut self.tx)))
    }

    fn transmit(&mut self, _: At) -> Option<Tx<'_>> {
        self.has_room().then_some(Tx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = MTU + ETHERNET;
        c.checksum.tcp = Checksum::None;
        c.checksum.udp = Checksum::None;
        c
    }
}

pub struct Stack {
    pub(super) dev: Shared,
    pub(super) link: Arc<Link>,
    pub(super) ear: UnixStream,
    pub(super) setup: Setup,
    pub(super) cable: Cable,
    iface: Interface,
    pub(super) socks: SocketSet<'static>,
    pub(super) flows: Vec<Flow>,
    /// The other guests that this one reaches whatever its setup says.
    backends: Vec<Backend>,
    /// Connections being made for the guest, with the SYN each will answer.
    pub(super) dialing: HashMap<Key, (Far, Vec<u8>)>,
    pub(super) udp: HashMap<Key, (UdpSocket, Instant)>,
    pub(super) born: Instant,
}

impl Stack {
    pub(super) fn new(dev: Shared, setup: Setup) -> io::Result<Stack> {
        for (l, _) in &setup.ports {
            l.set_nonblocking(true)?;
        }
        let (link, ear) = {
            let card = &mut lock(&dev).dev;
            (card.link(), card.ear.take())
        };
        let ear = ear.ok_or_else(|| io::Error::other("it has a stack"))?;
        let mut cable = Cable {
            room: WAITING,
            ..Cable::default()
        };
        let mut c = Config::new(HardwareAddress::Ethernet(GATEWAY));
        let mut seed = [0; 8];
        crate::rng::random(&mut seed)?;
        c.random_seed = u64::from_le_bytes(seed);
        let mut iface = Interface::new(c, &mut cable, At::ZERO);
        iface.update_ip_addrs(|a| {
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(GUEST_GATEWAY), GUEST_PREFIX_LEN));
        });
        // It answers for every address the guest connects to.
        iface.set_any_ip(true);
        iface
            .routes_mut()
            .add_default_ipv4_route(GUEST_GATEWAY)
            .map_err(io::Error::other)?;
        Ok(Stack {
            dev,
            link,
            ear,
            setup,
            cable,
            iface,
            socks: SocketSet::new(Vec::new()),
            flows: Vec::new(),
            backends: Vec::new(),
            dialing: HashMap::new(),
            udp: HashMap::new(),
            born: Instant::now(),
        })
    }

    /// Does what there is to do, and waits for more.
    pub(super) fn step(&mut self) {
        self.link.rung.store(false, Ordering::SeqCst);
        let sent = std::mem::take(&mut *lock(&self.link.sent));
        // What the guest said before one of them was still for whom it could reach then.
        for f in sent {
            self.take(f);
        }
        let orders = std::mem::take(&mut *lock(&self.link.orders));
        for o in orders {
            match o {
                Order::Reach(backends, tell) => {
                    self.reach(backends);
                    let _ = tell.send(());
                }
                Order::Join(c) => self.client(Far::Vm(c), GAME_PORT),
            }
        }
        self.room();
        self.turn();
        self.deliver();
        self.room();
        for i in self.wait() {
            self.accept(i);
        }
        self.dialed();
        self.datagrams();
    }

    fn now(&self) -> At {
        At::from_micros(self.born.elapsed().as_micros() as i64)
    }

    /// Hands the stack the guest's next frame; whether there was one, and room for an answer.
    fn frame(&mut self) -> bool {
        let now = self.now();
        let r = self
            .iface
            .poll_ingress_single(now, &mut self.cable, &mut self.socks);
        // One that the guest gave up on would listen from here on.
        for f in self.flows.iter().filter(|f| !f.up) {
            let s = self.socks.get_mut::<tcp::Socket>(f.guest);
            if s.is_listening() {
                s.abort();
            }
        }
        !matches!(r, PollIngressSingleResult::None)
    }

    pub(super) fn poll(&mut self) {
        while self.frame() {}
        self.iface
            .poll_egress(self.now(), &mut self.cable, &mut self.socks);
    }

    /// Sees how many more frames the card takes. If none, it rings as soon as it does.
    pub(super) fn room(&mut self) {
        let d = lock(&self.dev);
        self.cable.room = WAITING.saturating_sub(d.dev.waiting.len());
        self.link.full.store(self.cable.room == 0, Ordering::SeqCst);
    }

    /// Waits for the guest, a socket or the stack's own next deadline; the listeners with a client. What
    /// can't be worked on right now, for want of room, is not waited for.
    pub(super) fn wait(&mut self) -> Vec<usize> {
        let mut fds = Vec::new();
        let mut add = |fd: RawFd, events| {
            fds.push(libc::pollfd {
                fd,
                events,
                revents: 0,
            });
        };
        add(self.ear.as_raw_fd(), libc::POLLIN);
        for (l, _) in &self.setup.ports {
            add(l.as_raw_fd(), libc::POLLIN);
        }
        if self.cable.room > 0 {
            for (c, _) in self.dialing.values() {
                add(c.as_raw_fd(), libc::POLLOUT);
            }
        }
        for f in &self.flows {
            let can_send = self.socks.get::<tcp::Socket>(f.guest).can_send();
            let mut events = 0;
            if f.up && can_send {
                events |= libc::POLLIN;
            }
            if f.stuck {
                events |= libc::POLLOUT;
            }
            if events != 0
                && let Some(h) = &f.host
            {
                add(h.as_raw_fd(), events);
            }
        }
        if self.cable.room > 0 {
            for (u, _) in self.udp.values() {
                add(u.as_raw_fd(), libc::POLLIN);
            }
        }
        // Without room all of them wait for the guest, whose next buffers ring the bell.
        let mut at_most = match self.iface.poll_delay(self.now(), &self.socks) {
            Some(d) if self.cable.room > 0 => Some(Duration::from_micros(d.total_micros())),
            _ => None,
        };
        let mut within = |d| at_most = Some(at_most.map_or(d, |m: Duration| m.min(d)));
        if self.cable.room > 0 && !self.cable.rx.is_empty() {
            within(Duration::ZERO);
        }
        if self.flows.iter().any(Flow::waits) {
            within(ANSWER / 10);
        }
        if !self.udp.is_empty() {
            within(UDP_IDLE / 6);
        }
        let at_most = at_most.map_or(-1, |d| i32::try_from(d.as_millis()).unwrap_or(i32::MAX));
        // SAFETY: a live array of its own length. A failure (EINTR) only means looking again.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, at_most) };
        if fds[0].revents != 0 {
            let _ = self.ear.read(&mut [0; 8]);
        }
        (0..self.setup.ports.len())
            .filter(|i| fds[1 + i].revents != 0)
            .collect()
    }

    /// A frame of the guest.
    pub(super) fn take(&mut self, f: Vec<u8>) {
        match wants(&f) {
            Wants::Udp(key, data) => {
                if self.setup.egress {
                    self.send(key, data);
                }
            }
            // One to the gateway itself goes on to the stack, where nobody ever listens.
            Wants::Connect(key) if *key.1.ip() != GUEST_GATEWAY => self.connect(key, f),
            Wants::Connect(_) | Wants::Stack => self.pass(f),
            Wants::Nothing => {}
        }
    }

    /// Hands the stack a frame.
    fn pass(&mut self, f: Vec<u8>) {
        if self.cable.rx.len() < WAITING {
            self.cable.rx.push_back(f);
        }
    }

    /// The guest reaches `backends` from now on: its connections to those it did before end here.
    pub(super) fn reach(&mut self, backends: Vec<Backend>) {
        let old = std::mem::replace(&mut self.backends, backends);
        let now = &self.backends;
        let gone = |k: &Key| old.iter().any(|b| b.at == k.1 && !now.contains(b));
        for f in self.flows.iter_mut().filter(|f| f.out.as_ref().is_some_and(gone)) {
            if f.host.is_some() {
                f.reset(self.socks.get_mut(f.guest));
            }
        }
        let over: Vec<Key> = self.dialing.keys().filter(|k| gone(k)).copied().collect();
        for k in over {
            if let Some((_, syn)) = self.dialing.remove(&k) {
                self.pass(syn); // nobody listens there: it is reset
            }
        }
    }

    /// Starts to connect the guest to `to`, if it may go there and somebody answers.
    fn dial(&self, to: SocketAddrV4) -> Option<Far> {
        if let Some(b) = self.backends.iter().find(|b| b.at == to) {
            return Far::game(&b.vsock).ok();
        }
        let may = self.setup.egress && !(self.setup.off_limits)(*to.ip());
        may.then(|| dial(to).ok()).flatten().map(Far::from)
    }

    /// The guest asks for a connection to `key`.
    pub(super) fn connect(&mut self, key: Key, syn: Vec<u8>) {
        if let Some((_, waiting)) = self.dialing.get_mut(&key) {
            *waiting = syn; // again, or anew from the same port: this is the one to answer
            return;
        }
        if let Some(f) = self.flows.iter().find(|f| f.out == Some(key)) {
            // Until it is up its answer is still on the way, or the guest gave it up and asks anew; once
            // it is over the guest's reset is.
            if !f.waits() {
                self.pass(syn);
            }
            return;
        }
        let mine = self.flows.iter().filter(|f| f.out.is_some()).count() + self.dialing.len();
        if mine < FLOWS
            && let Some(c) = self.dial(key.1)
        {
            self.dialing.insert(key, (c, syn));
        } else {
            self.pass(syn); // nobody listens there: it is reset
        }
    }

    /// Connections for the guest that came through or failed.
    pub(super) fn dialed(&mut self) {
        let done: Vec<Key> = self
            .dialing
            .iter()
            .filter(|(_, (c, _))| ready(c.as_raw_fd(), libc::POLLOUT, Duration::ZERO))
            .map(|(k, _)| *k)
            .collect();
        for key in done {
            if !self.cable.has_room() {
                return; // later
            }
            let Some((c, syn)) = self.dialing.remove(&key) else {
                continue;
            };
            let mut s = socket();
            let here = IpListenEndpoint {
                addr: Some(IpAddress::Ipv4(*key.1.ip())),
                port: key.1.port(),
            };
            if !c.connected() || s.listen(here).is_err() {
                self.pass(syn);
                continue;
            }
            let h = self.socks.add(s);
            self.cable.rx.push_front(syn);
            self.frame();
            if self.socks.get::<tcp::Socket>(h).state() == tcp::State::SynReceived {
                self.flows.push(Flow::new(h, c, Some(key)));
            } else {
                self.socks.remove(h); // it made no sense
            }
        }
    }

    /// The clients waiting at forwarded port `i`.
    fn accept(&mut self, i: usize) {
        loop {
            match self.setup.ports[i].0.accept() {
                Ok((c, _)) => self.client(c.into(), self.setup.ports[i].1),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(_) => {
                    // No descriptors left, say: not again right away.
                    std::thread::sleep(Duration::from_millis(10));
                    return;
                }
            }
        }
    }

    pub(super) fn client(&mut self, c: Far, port: u16) {
        // A proxy that has as many as there may be shuts out nobody else, nor do they shut it out.
        let alike = self.flows.iter().filter(|f| f.out.is_none() && f.vm == c.is_vm());
        if alike.count() >= FLOWS || c.prepare().is_err() {
            return;
        }
        self.pass(introduction());
        self.poll();
        // A port no live connection has: there are more of them than flows.
        let mine = loop {
            let p = CLIENT_PORTS.0 + self.link.next_port.fetch_add(1, Ordering::SeqCst) % CLIENT_PORTS.1;
            let taken = self.flows.iter().any(|f| {
                let s = self.socks.get::<tcp::Socket>(f.guest);
                f.out.is_none() && s.local_endpoint().is_some_and(|e| e.port == p)
            });
            if !taken {
                break p;
            }
        };
        let mut s = socket();
        let (to, from) = (
            (IpAddress::Ipv4(GUEST_IP), port),
            (IpAddress::Ipv4(GUEST_GATEWAY), mine),
        );
        if s.connect(self.iface.context(), to, from).is_ok() {
            let h = self.socks.add(s);
            self.flows.push(Flow::new(h, c, None));
        }
    }

    /// Moves data both ways until nothing moves, and drops the connections that are over.
    pub(super) fn turn(&mut self) {
        for _ in 0..64 {
            self.poll();
            let (mut moved, socks) = (false, &mut self.socks);
            self.flows.retain_mut(|f| {
                moved |= f.turn(socks.get_mut(f.guest));
                if f.over {
                    socks.remove(f.guest);
                }
                !f.over
            });
            if !moved {
                break;
            }
        }
    }

    /// Hands the card what the stack sent. A card that is off (its guest is still starting) gets
    /// nothing, like one whose cable is out.
    pub(super) fn deliver(&mut self) {
        if self.cable.tx.is_empty() {
            return;
        }
        let frames = std::mem::take(&mut self.cable.tx);
        lock(&self.dev).with(|c, q, m| {
            if !q[0].ready {
                return Ok(false);
            }
            c.waiting.extend(frames);
            c.deliver(&mut q[0], m)
        });
    }

    /// Sends a datagram of the guest.
    pub(super) fn send(&mut self, key: Key, data: &[u8]) {
        if !self.udp.contains_key(&key) {
            if (self.setup.off_limits)(*key.1.ip()) {
                return;
            }
            if self.udp.len() >= FLOWS
                && let Some(old) = self.udp.iter().min_by_key(|(_, (_, last))| *last)
            {
                let old = *old.0;
                self.udp.remove(&old);
            }
            let Ok(u) = open(key) else { return };
            self.udp.insert(key, (u, Instant::now()));
        }
        let Some((u, last)) = self.udp.get_mut(&key) else {
            return;
        };
        *last = Instant::now();
        if let Err(e) = u.send(data) {
            // This one is lost, as datagrams are: there is no room, it is too large, or nobody listened to
            // the one before. Anything else says that the socket is no good any more (this machine has
            // another address now, say): the next one gets a new one.
            let only_this = matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::ConnectionRefused)
                || matches!(e.raw_os_error(), Some(libc::EMSGSIZE | libc::ENOBUFS));
            if !only_this {
                self.udp.remove(&key);
            }
        }
    }

    fn datagrams(&mut self) {
        let mut b = [0; 64 << 10];
        let cable = &mut self.cable;
        for ((to, from), (u, last)) in &mut self.udp {
            while cable.has_room()
                && let Ok(n) = u.recv(&mut b)
            {
                *last = Instant::now();
                if n <= LARGEST_DATAGRAM {
                    cable.tx.push(datagram(*from, *to, &b[..n]));
                }
            }
        }
        self.udp.retain(|_, (_, last)| last.elapsed() < UDP_IDLE);
    }
}

/// A socket for the guest's datagrams to `key`, and the answers.
fn open(key: Key) -> io::Result<UdpSocket> {
    let u = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    u.set_nonblocking(true)?;
    // macOS sends no more than 9 KiB at once without it, and the guest's link takes more.
    let room: libc::c_int = 64 << 10;
    let _ = set(u.as_raw_fd(), libc::SO_SNDBUF, &room);
    u.connect(key.1)?;
    Ok(u)
}
