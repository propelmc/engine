use super::card::{FEATURES, HEADER};
use super::flow::{Far, cut, set, socket};
use super::frame::{
    ETHERNET, GATEWAY, GUEST, Key, LARGEST_DATAGRAM, MTU, Wants, datagram, introduction, wants,
};
use super::stack::{Cable, FLOWS, Stack};
use super::*;
use crate::device::testkit::Lines;
use crate::device::{Device, Mmio, Virtio};
use crate::mem::GuestMem;
use crate::queue::Queue;
use crate::queue::testkit::{Driver, START, buf, mem};
use crate::vsock::{self, Vsock};
use crate::wire::Backend;
use crate::{lock, ready};
use propel_proto::guest::{GAME_PORT, GUEST_GATEWAY, GUEST_IP, GUEST_PREFIX_LEN};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::socket::tcp;
use smoltcp::time::Instant as At;
use smoltcp::wire::{
    HardwareAddress, IpAddress, IpCidr, IpProtocol, Ipv4Packet, Ipv4Repr, TcpControl, TcpPacket, TcpRepr,
    TcpSeqNumber, TcpTimestampRepr,
};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddrV4, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Instant;

const LIMIT: Duration = Duration::from_secs(10);
/// Where the guest's receive and transmit buffers are: 16 of 4 KiB, 16 of 20 KiB.
const IN: u64 = START + 0x1_0000;
const OUT: u64 = START + 0x4_0000;

/// Waits until `f` gives something.
fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + LIMIT;
    loop {
        if let Some(r) = f() {
            return r;
        }
        assert!(Instant::now() < end, "{what}");
        sleep(Duration::from_millis(1));
    }
}

/// The guest's card driver: frames in and out of the queues.
struct Nic {
    dev: Shared,
    m: Arc<GuestMem>,
    rx: Driver,
    tx: Driver,
    offered: HashMap<u16, u64>,
    sent: u64,
}

impl Nic {
    fn new(dev: Shared, m: Arc<GuestMem>) -> Nic {
        let mut n = Nic {
            dev,
            m,
            rx: Driver::new(START, 16),
            tx: Driver::new(START + 0x2000, 16),
            offered: HashMap::new(),
            sent: 0,
        };
        for i in 0..16 {
            n.offer(IN + i * 0x1000);
        }
        n
    }
    fn plug_in(&self) {
        let mut d = lock(&self.dev);
        d.set_queue(0, &self.rx.q);
        d.set_queue(1, &self.tx.q);
    }
    fn offer(&mut self, at: u64) {
        let h = self.rx.offer(&self.m, &[buf(at, 4096, true)]);
        self.offered.insert(h, at);
    }
    fn receive(&mut self) -> Vec<Vec<u8>> {
        let (mut frames, mut left) = (Vec::new(), 0);
        let mut f = Vec::new();
        let done = self.rx.answers(&self.m);
        for (h, n) in &done {
            let at = self.offered[h];
            let mut b = vec![0; *n as usize];
            self.m.get(at, &mut b).unwrap();
            if left == 0 {
                assert_eq!(b[0], 2);
                left = u16::from_le_bytes([b[10], b[11]]);
                b.drain(..HEADER);
            }
            f.extend(b);
            left -= 1;
            if left == 0 {
                frames.push(std::mem::take(&mut f));
            }
        }
        assert_eq!(left, 0, "half a frame");
        for (h, _) in &done {
            self.offer(self.offered[h]);
        }
        if !done.is_empty() {
            lock(&self.dev).with(|c, q, m| c.notify(0, q, m));
        }
        frames
    }
    fn send(&mut self, frame: &[u8]) {
        let at = OUT + self.sent % 16 * 0x5000;
        self.sent += 1;
        self.m.put(at, &[0; HEADER]).unwrap();
        self.m.put(at + HEADER as u64, frame).unwrap();
        self.tx
            .offer(&self.m, &[buf(at, (HEADER + frame.len()) as u32, false)]);
        lock(&self.dev).with(|c, q, m| c.notify(1, q, m));
    }
}

/// What a test asks of the guest's TCP/IP.
enum Ask {
    /// Listens on a port; every connection echoes what it gets, then hangs up with its client.
    Echo(u16),
    /// Connects to an address, sends this and says that this was all; gives everything it gets until the
    /// other side ends.
    Fetch(SocketAddrV4, Vec<u8>, Sender<Option<Vec<u8>>>),
    /// A raw frame, and every frame that comes back which isn't TCP.
    Raw(Vec<u8>),
    /// Resets every connection to an echo.
    Reset,
    /// Listens on a port, and reads nothing until it is told to; then everything, which it gives at the end.
    Listen(u16, Receiver<()>, Sender<Vec<u8>>),
}

struct Guest {
    ask: Sender<Ask>,
    raw: Receiver<Vec<u8>>,
    link: Arc<Link>,
    ports: Vec<u16>,
}

/// A guest behind a card: ports 80 and 81 forwarded, this machine's loopback allowed instead of
/// off limits. `late`: it only starts its driver when it is asked for something.
fn guest(egress: bool, late: bool) -> Guest {
    let (dev, m, setup) = rig(egress);
    let g = Guest::new(dev.clone(), m, &setup, late);
    start(dev, setup).unwrap();
    g
}

/// A guest whose other end only moves when the test says so.
struct Bench {
    guest: Guest,
    stack: Stack,
}

impl Bench {
    fn new(egress: bool) -> Bench {
        let (dev, m, setup) = rig(egress);
        Bench {
            guest: Guest::new(dev.clone(), m, &setup, false),
            stack: Stack::new(dev, setup).unwrap(),
        }
    }
    fn until(&mut self, what: &str, mut f: impl FnMut(&Stack) -> bool) {
        let end = Instant::now() + LIMIT;
        while !f(&self.stack) {
            assert!(Instant::now() < end, "{what}");
            step(&mut self.stack);
        }
    }
    /// [`Bench::until`] `told` has something.
    fn answer<T>(&mut self, what: &str, told: &Receiver<T>) -> T {
        let mut got = None;
        self.until(what, |_| {
            got = told.try_recv().ok();
            got.is_some()
        });
        got.unwrap()
    }
}

/// The guest's ports whose connections `s` is about to refuse (the last byte of each).
fn resets(s: &Stack) -> Vec<u8> {
    let all = s.cable.tx.iter().filter(|f| f[23] == 6 && f[47] & 4 != 0);
    all.map(|f| f[37]).collect()
}

/// One step that doesn't wait.
fn step(s: &mut Stack) {
    let _ = (&s.link.bell).write(&[1]);
    s.step();
}

/// A card, the guest's memory, and what its network is to be ([`guest`]).
fn rig(egress: bool) -> (Shared, Arc<GuestMem>, Setup) {
    let m = Arc::new(mem());
    let dev = Arc::new(Mutex::new(Virtio::new(
        Card::new(16380).unwrap(),
        m.clone(),
        Arc::new(Lines::default()),
        1,
    )));
    let ports = [80, 81].map(|p| (TcpListener::bind("127.0.0.1:0").unwrap(), p));
    let setup = Setup {
        ports: ports.into(),
        egress,
        off_limits: |ip| !ip.is_loopback(),
    };
    (dev, m, setup)
}

type Fetching = (SocketHandle, Vec<u8>, Vec<u8>, Sender<Option<Vec<u8>>>, bool);
type Listening = (SocketHandle, Receiver<()>, Sender<Vec<u8>>, bool, Vec<u8>);

/// The guest's own TCP/IP, on the same library.
fn run(mut nic: Nic, asked: &Receiver<Ask>, raw: &Sender<Vec<u8>>, late: bool) {
    let mut cable = Cable {
        room: 1 << 20,
        ..Cable::default()
    };
    let mut c = Config::new(HardwareAddress::Ethernet(GUEST));
    c.random_seed = 7;
    let mut iface = Interface::new(c, &mut cable, At::ZERO);
    iface.update_ip_addrs(|a| {
        a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IP), GUEST_PREFIX_LEN))
            .unwrap();
    });
    iface.routes_mut().add_default_ipv4_route(GUEST_GATEWAY).unwrap();
    let born = Instant::now();
    let mut socks = SocketSet::new(Vec::new());
    let mut echoes: Vec<SocketHandle> = Vec::new();
    let mut fetching: Vec<Fetching> = Vec::new();
    let mut listening: Vec<Listening> = Vec::new();
    let mut port = 1000;
    let mut on = !late;
    if on {
        nic.plug_in();
    }
    loop {
        // Before the asking is looked at: a client that comes after `Echo` was asked for finds it listening.
        for f in if on { nic.receive() } else { Vec::new() } {
            if f[12..14] == [8, 0] && f[23] != 6 {
                let _ = raw.send(f);
            } else {
                cable.rx.push_back(f);
            }
        }
        loop {
            match asked.try_recv() {
                Ok(a) => {
                    if !std::mem::replace(&mut on, true) {
                        nic.plug_in();
                    }
                    match a {
                        Ask::Echo(p) => {
                            for _ in 0..8 {
                                let mut s = socket();
                                s.listen(p).unwrap();
                                echoes.push(socks.add(s));
                            }
                        }
                        Ask::Fetch(to, data, tell) => {
                            let mut s = socket();
                            port += 1;
                            s.connect(iface.context(), (IpAddress::Ipv4(*to.ip()), to.port()), port)
                                .unwrap();
                            fetching.push((socks.add(s), data, Vec::new(), tell, false));
                        }
                        Ask::Raw(f) => nic.send(&f),
                        Ask::Listen(p, go, tell) => {
                            let mut s = socket();
                            s.listen(p).unwrap();
                            listening.push((socks.add(s), go, tell, false, Vec::new()));
                        }
                        Ask::Reset => {
                            for h in echoes.drain(..) {
                                socks.get_mut::<tcp::Socket>(h).abort();
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        }
        iface.poll(
            At::from_micros(born.elapsed().as_micros() as i64),
            &mut cable,
            &mut socks,
        );
        for h in &echoes {
            let s = socks.get_mut::<tcp::Socket>(*h);
            while s.can_recv() && s.can_send() {
                let mut b = vec![0; 32 << 10];
                let n =
                    s.recv_slice(&mut b[..s.send_capacity().min(32 << 10) - s.send_queue().min(32 << 10)]);
                let Ok(n @ 1..) = n else { break };
                assert_eq!(s.send_slice(&b[..n]).unwrap(), n);
            }
            if s.state() == tcp::State::CloseWait && !s.can_recv() {
                s.close();
            }
        }
        listening.retain_mut(|(h, go, tell, on, got)| {
            *on |= go.try_recv().is_ok();
            let s = socks.get_mut::<tcp::Socket>(*h);
            while *on && s.can_recv() {
                let _ = s.recv(|b| {
                    got.extend_from_slice(b);
                    (b.len(), ())
                });
            }
            let over = *on && !s.is_listening() && !s.may_recv();
            if over {
                s.close();
                let _ = tell.send(std::mem::take(got));
            }
            !over
        });
        fetching.retain_mut(|(h, data, got, tell, up)| {
            let s = socks.get_mut::<tcp::Socket>(*h);
            *up |= s.may_send();
            if s.can_send() && !data.is_empty() {
                let n = s.send_slice(data).unwrap();
                data.drain(..n);
            }
            if *up && data.is_empty() {
                s.close();
            }
            while s.can_recv() {
                let _ = s.recv(|b| {
                    got.extend_from_slice(b);
                    (b.len(), ())
                });
            }
            let over = if *up { !s.may_recv() } else { !s.is_open() };
            if over {
                let _ = tell.send(up.then(|| std::mem::take(got)));
                s.close();
            }
            !over
        });
        for f in std::mem::take(&mut cable.tx) {
            nic.send(&f);
        }
        std::thread::sleep(Duration::from_micros(100));
    }
}

/// Gives `s` one of its buffers, of a size that macOS then doesn't change by itself.
fn buffer(s: &impl AsRawFd, which: libc::c_int) {
    set::<libc::c_int>(s.as_raw_fd(), which, &(64 << 10)).unwrap();
}

fn connect(port: u16) -> TcpStream {
    let c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(LIMIT)).unwrap();
    c.set_write_timeout(Some(LIMIT)).unwrap();
    c
}

/// Sends `data` to an echo and reads it back.
fn echo(port: u16, data: &[u8]) {
    let mut c = connect(port);
    let mut w = c.try_clone().unwrap();
    let mine = data.to_vec();
    let t = std::thread::spawn(move || {
        w.write_all(&mine).unwrap();
        w.shutdown(Shutdown::Write).unwrap();
    });
    let mut got = Vec::new();
    c.read_to_end(&mut got).unwrap();
    t.join().unwrap();
    assert!(got == data, "{} bytes of {}", got.len(), data.len());
}

#[test]
fn clients_reach_the_guests_ports() {
    let g = guest(false, false);
    g.ask.send(Ask::Echo(80)).unwrap();
    echo(g.ports[0], b"hello");
    // More than any buffer on the way holds, and several at once.
    let big: Vec<u8> = (0..3_000_000u32).map(|i| ((i * 7) >> 3) as u8).collect();
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| echo(g.ports[0], &big));
        }
    });
    // Its ports went round (it started near the last one) and are remembered.
    assert_eq!(g.link.next_port.load(Ordering::SeqCst), 16385);
    // Nobody listens on the other port: the client is hung up on, sometimes before it knows it is through.
    if let Ok(mut c) = TcpStream::connect(("127.0.0.1", g.ports[1])) {
        c.set_read_timeout(Some(LIMIT)).unwrap();
        let end = c.read(&mut [0; 1]);
        assert!(matches!(end, Ok(0)) || end.is_err_and(|e| e.kind() == ErrorKind::ConnectionReset));
    }
}

#[test]
fn a_client_that_leaves_ends_the_guests_side() {
    let g = guest(false, false);
    g.ask.send(Ask::Echo(80)).unwrap();
    for _ in 0..30 {
        let mut c = connect(g.ports[0]);
        c.write_all(b"x").unwrap();
        let mut b = [0];
        c.read_exact(&mut b).unwrap();
        // Unread data left behind: the host's socket is reset, not closed.
        c.write_all(&[1; 5000]).unwrap();
        sleep(Duration::from_millis(1));
        if c.peek(&mut b).is_ok() {
            drop(c);
        }
        // The guest has only eight sockets: each must come free again.
        g.ask.send(Ask::Echo(80)).unwrap();
    }
    echo(g.ports[0], b"still there");
}

#[test]
fn a_guest_that_starts_late_is_still_reached() {
    let g = guest(false, true);
    let mut c = connect(g.ports[0]);
    c.write_all(b"early").unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    sleep(Duration::from_millis(50));
    g.ask.send(Ask::Echo(80)).unwrap();
    let mut got = String::new();
    c.read_to_string(&mut got).unwrap();
    assert_eq!(got, "early");
}

#[test]
fn whoever_leaves_in_the_middle_leaves_nothing_behind() {
    let mut s = Bench::new(false);
    s.guest.ask.send(Ask::Echo(80)).unwrap();
    // Clients that go away while the guest still has a lot to say to them.
    for _ in 0..6 {
        let mut c = connect(s.guest.ports[0]);
        c.set_nonblocking(true).unwrap();
        let end = Instant::now() + LIMIT;
        while s.stack.flows.iter().all(|f| !f.stuck) {
            let _ = c.write(&[1; 60_000]);
            step(&mut s.stack);
            assert!(Instant::now() < end, "the echo never gets stuck");
        }
        drop(c);
        s.until("the client's connection is over", |s| s.flows.is_empty());
    }
    assert_eq!(s.stack.socks.iter().count(), 0);
    // The guest's side is reset: its client must not take that for the end of what there was.
    s.guest.ask.send(Ask::Echo(80)).unwrap();
    let mut c = connect(s.guest.ports[0]);
    c.write_all(b"half").unwrap();
    s.until("the echo", |_| ready(c.as_raw_fd(), libc::POLLIN, Duration::ZERO));
    c.read_exact(&mut [0; 4]).unwrap();
    s.guest.ask.send(Ask::Reset).unwrap();
    s.until("the reset", |s| s.flows.is_empty());
    let e = c.read(&mut [0; 1]).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::ConnectionReset);
}

/// A server of this machine that answers what it gets, backwards; where it is.
fn server() -> SocketAddrV4 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, l.local_addr().unwrap().port());
    std::thread::spawn(move || {
        for mut c in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut b = [0; 1000];
                let n = c.read(&mut b).unwrap();
                b[..n].reverse();
                c.write_all(&b[..n]).unwrap();
            });
        }
    });
    at
}

impl Guest {
    fn new(dev: Shared, m: Arc<GuestMem>, setup: &Setup, late: bool) -> Guest {
        let link = lock(&dev).dev.link();
        let ports = setup.ports.iter().map(|(l, _)| l.local_addr().unwrap().port());
        let ports = ports.collect();
        let (ask, asked) = channel();
        let (raw_out, raw) = channel();
        std::thread::spawn(move || run(Nic::new(dev, m), &asked, &raw_out, late));
        Guest {
            ask,
            raw,
            link,
            ports,
        }
    }
    fn fetch(&self, to: SocketAddrV4, data: &[u8]) -> Option<Vec<u8>> {
        let (tell, told) = channel();
        self.ask.send(Ask::Fetch(to, data.to_vec(), tell)).unwrap();
        told.recv_timeout(LIMIT).unwrap()
    }
}

#[test]
fn egress_reaches_what_is_allowed_and_nothing_else() {
    let at = server();
    let g = guest(true, false);
    for _ in 0..3 {
        assert_eq!(g.fetch(at, b"abc").unwrap(), b"cba");
    }
    // Nobody listens there, and an address that is blocked: both are refused at once.
    let closed = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, l.local_addr().unwrap().port())
    };
    assert_eq!(g.fetch(closed, b"abc"), None);
    assert_eq!(g.fetch(SocketAddrV4::new([10, 1, 2, 3].into(), 80), b"abc"), None);
    assert_eq!(g.fetch(SocketAddrV4::new(GUEST_GATEWAY, at.port()), b"abc"), None);
    // Without egress nothing goes out.
    let g = guest(false, false);
    assert_eq!(g.fetch(at, b"abc"), None);
}

/// A UDP packet of the guest from its port 5000.
fn udp(to: SocketAddrV4, data: &[u8]) -> Vec<u8> {
    let mut f = datagram(SocketAddrV4::new(GUEST_IP, 5000), to.port(), data);
    let mut p = Ipv4Packet::new_unchecked(&mut f[ETHERNET..]);
    p.set_dst_addr(*to.ip());
    p.fill_checksum();
    f
}

#[test]
fn datagrams_are_relayed_both_ways() {
    let far = UdpSocket::bind("127.0.0.1:0").unwrap();
    far.set_read_timeout(Some(LIMIT)).unwrap();
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, far.local_addr().unwrap().port());
    let g = guest(true, false);
    let mut b = [0; 100];
    let mut from = None;
    for word in [&b"one"[..], b"three"] {
        g.ask.send(Ask::Raw(udp(at, word))).unwrap();
        let (n, who) = far.recv_from(&mut b).unwrap();
        assert_eq!(&b[..n], word);
        assert_eq!(*from.get_or_insert(who), who, "one flow, one socket");
        far.send_to(b"answer", who).unwrap();
        let f = g.raw.recv_timeout(LIMIT).unwrap();
        assert_eq!(f, datagram(at, 5000, b"answer"));
    }
    // Too large for the link, to a blocked address, and without egress: gone.
    buffer(&far, libc::SO_SNDBUF); // macOS sends no more than 9 KiB at once without it
    far.send_to(&vec![0; LARGEST_DATAGRAM + 1], from.unwrap())
        .unwrap();
    g.ask
        .send(Ask::Raw(udp(SocketAddrV4::new([10, 0, 0, 1].into(), 9), b"x")))
        .unwrap();
    let h = guest(false, false);
    h.ask.send(Ask::Raw(udp(at, b"x"))).unwrap();
    far.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    assert!(far.recv_from(&mut b).is_err());
    assert!(g.raw.try_recv().is_err());
}

/// A TCP packet of the guest from its port `port`, which none of its sockets sent.
fn segment(to: SocketAddrV4, port: u16, control: TcpControl, ack: Option<i32>) -> Vec<u8> {
    let tcp = TcpRepr {
        src_port: port,
        dst_port: to.port(),
        control,
        seq_number: TcpSeqNumber(9),
        ack_number: ack.map(TcpSeqNumber),
        window_len: u16::MAX,
        window_scale: None,
        max_seg_size: None,
        sack_permitted: false,
        sack_ranges: [None; 3],
        timestamp: None::<TcpTimestampRepr>,
        payload: &[],
    };
    let ip = Ipv4Repr {
        src_addr: GUEST_IP,
        dst_addr: *to.ip(),
        next_header: IpProtocol::Tcp,
        payload_len: tcp.buffer_len(),
        hop_limit: 64,
    };
    let mut f = vec![0; ETHERNET + ip.buffer_len() + ip.payload_len];
    f[..6].copy_from_slice(GATEWAY.as_bytes());
    f[6..12].copy_from_slice(GUEST.as_bytes());
    f[12] = 8;
    let mut p = Ipv4Packet::new_unchecked(&mut f[ETHERNET..]);
    ip.emit(&mut p, &ChecksumCapabilities::default());
    tcp.emit(
        &mut TcpPacket::new_unchecked(p.payload_mut()),
        &GUEST_IP.into(),
        &IpAddress::from(*to.ip()),
        &ChecksumCapabilities::ignored(),
    );
    f
}

/// The SYN of a socket that the guest has closed since.
fn syn(to: SocketAddrV4, port: u16) -> Vec<u8> {
    segment(to, port, TcpControl::Syn, None)
}

#[test]
fn a_connection_the_guest_gave_up_is_nobodys() {
    let (at, t) = (server(), Instant::now());
    let mut s = Bench::new(true);
    let ask = s.guest.ask.clone();
    for port in 7000..7020 {
        // Twice, the way a guest asks again; it resets the answer.
        ask.send(Ask::Raw(syn(at, port))).unwrap();
        ask.send(Ask::Raw(syn(at, port))).unwrap();
    }
    s.until("the guest is answered", |s| !s.flows.is_empty());
    // One that it does want gets its own answer in between, every time.
    for i in 0..5 {
        let (tell, told) = channel();
        ask.send(Ask::Fetch(at, vec![b'a', b'0' + i], tell)).unwrap();
        assert_eq!(s.answer("an answer", &told), Some(vec![b'0' + i, b'a']));
    }
    s.until("the others are over", |s| {
        s.flows.is_empty() && s.dialing.is_empty()
    });
    assert_eq!(s.stack.socks.iter().count(), 0, "no listener is left");
    assert!(t.elapsed() < ANSWER / 2, "all of them heard of it at once");
    // A SYN to nowhere is refused, whoever is being connected at the time.
    let nowhere = SocketAddrV4::new([10, 1, 2, 3].into(), at.port());
    s.stack.room();
    s.stack.take(syn(nowhere, 7000));
    s.stack.connect((7001, at), syn(at, 7001));
    until("it came through", || {
        s.stack.dialed();
        (!s.stack.flows.is_empty()).then_some(())
    });
    assert_eq!(s.stack.cable.rx.len(), 1);
    s.stack.poll();
    assert_eq!(resets(&s.stack), [(7000 % 256) as u8]);
}

#[test]
fn a_guest_that_does_not_answer_costs_its_own_clients_only() {
    let (dev, _, setup) = rig(true);
    let port = setup.ports[0].0.local_addr().unwrap();
    lock(&dev).set_queue(0, &Driver::new(START, 16).q);
    let mut s = Stack::new(dev, setup).unwrap();
    crate::more_files();
    for _ in 0..FLOWS + 3 {
        let _client = TcpStream::connect(port).unwrap();
        let c = until("a client", || s.setup.ports[0].0.accept().ok());
        s.client(c.0.into(), 80);
        s.client(Far::Vm(UnixStream::pair().unwrap().0), 80);
    }
    // The others were hung up on; a proxy's players and this machine's clients take no room from each other.
    let of_vm = |s: &Stack| s.flows.iter().filter(|f| f.vm).count();
    assert_eq!((s.flows.len(), of_vm(&s)), (2 * FLOWS, FLOWS));
    // Its own connections still have all their room.
    s.take(syn(server(), 7000));
    assert_eq!(s.dialing.len(), 1);
    step(&mut s);
    let clients = |s: &Stack| s.flows.iter().filter(|f| f.out.is_none()).count();
    assert_eq!(clients(&s), 2 * FLOWS);
    for f in &mut s.flows {
        f.since -= ANSWER;
    }
    step(&mut s);
    // They are over for their clients, and still counted as before; the guest may hear of it for as long
    // again.
    assert_eq!(of_vm(&s), FLOWS);
    assert!(s.flows.iter().all(|f| f.out.is_some() || f.host.is_none()));
    for f in &mut s.flows {
        f.since -= ANSWER;
    }
    step(&mut s);
    assert_eq!(clients(&s), 0);
}

#[test]
fn nothing_piles_up_for_a_guest_that_takes_nothing() {
    let far = UdpSocket::bind("127.0.0.1:0").unwrap();
    far.set_read_timeout(Some(LIMIT)).unwrap();
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, far.local_addr().unwrap().port());
    let (dev, m, setup) = rig(true);
    let mut rx = Driver::new(START, 16);
    lock(&dev).set_queue(0, &rx.q);
    let mut s = Stack::new(dev.clone(), setup).unwrap();
    s.take(udp(at, b"x"));
    let who = far.recv_from(&mut [0; 9]).unwrap().1;
    for _ in 0..150 {
        for _ in 0..20 {
            far.send_to(&[0; 1000], who).unwrap();
            s.take(introduction()); // each asks for an answer
        }
        step(&mut s);
    }
    assert_eq!(lock(&dev).dev.waiting.len(), WAITING);
    assert!(s.link.full.load(Ordering::SeqCst));
    for _ in 0..3 * WAITING {
        s.take(introduction());
        s.take(syn(SocketAddrV4::new([10, 0, 0, 1].into(), 80), 7000));
    }
    assert_eq!(s.cable.rx.len(), WAITING);
    // There is room for one answer, then, while it is on its way, for all: the frames that are left
    // don't wait for a bell that rang already.
    lock(&dev).dev.waiting.pop_back();
    s.room();
    s.turn();
    lock(&dev).dev.waiting.clear();
    while s.ear.read(&mut [0; 8]).is_ok() {}
    s.deliver();
    s.room();
    let t = Instant::now();
    assert!(!s.cable.rx.is_empty());
    s.wait();
    assert!(
        t.elapsed() < Duration::from_secs(1),
        "it slept on frames it had room for"
    );
    // As soon as the guest takes what fills the card, the stack hears of it.
    lock(&dev).dev.waiting.resize(WAITING, vec![0; 60]);
    s.room();
    s.link.rung.store(false, Ordering::SeqCst);
    for i in 0..WAITING as u64 {
        rx.offer(&m, &[buf(IN + i % 16 * 0x1000, 4096, true)]);
        lock(&dev).with(|c, q, m| c.notify(0, q, m));
    }
    assert!(s.link.rung.load(Ordering::SeqCst) && !s.link.full.load(Ordering::SeqCst));
    // A driver that starts again finds nothing of what was for the last one.
    lock(&dev).dev.waiting.push_back(vec![1]);
    s.link.full.store(true, Ordering::SeqCst);
    dev.write(0x70, 0);
    assert!(lock(&dev).dev.waiting.is_empty() && !s.link.full.load(Ordering::SeqCst));
}

#[test]
fn more_flows_than_there_is_room_for_end_the_oldest() {
    let far = UdpSocket::bind("127.0.0.1:0").unwrap();
    far.set_read_timeout(Some(LIMIT)).unwrap();
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, far.local_addr().unwrap().port());
    let (dev, _, setup) = rig(true);
    let mut s = Stack::new(dev, setup).unwrap();
    crate::more_files();
    for port in 0..FLOWS as u16 + 5 {
        s.send((1000 + port, at), b"?");
        assert_eq!(far.recv_from(&mut [0; 9]).unwrap().0, 1, "{port}");
    }
    assert_eq!(s.udp.len(), FLOWS);
    assert!(!s.udp.contains_key(&(1000, at)) && s.udp.contains_key(&(1005, at)));
}

#[test]
fn this_machine_and_its_network_are_off_limits() {
    let own = own().unwrap();
    assert!(own.contains(&Ipv4Addr::LOCALHOST), "{own:?}");
    for ip in own {
        assert!(off_limits(ip), "{ip}");
    }
    assert!(off_limits([10, 1, 2, 3].into()) && !off_limits([1, 1, 1, 1].into()));
}

#[test]
fn frames_are_understood_however_short() {
    let key: Key = (5000, SocketAddrV4::new([1, 2, 3, 4].into(), 99));
    let f = udp(key.1, b"data");
    assert_eq!(wants(&f), Wants::Udp(key, b"data"));
    let connect = segment(key.1, 5000, TcpControl::Syn, None);
    assert_eq!(wants(&connect), Wants::Connect(key));
    for f in [&f, &connect] {
        for n in 0..f.len() {
            assert_eq!(wants(&f[..n]), Wants::Nothing, "{n}");
        }
    }
    for (control, ack) in [
        (TcpControl::Syn, Some(1)),
        (TcpControl::None, Some(1)),
        (TcpControl::Rst, None),
    ] {
        assert_eq!(wants(&segment(key.1, 5000, control, ack)), Wants::Stack);
    }
    // An IP header that says it is longer than the frame, one that is too short, and parts of packets.
    let odd = |at: usize, b: u8| {
        let mut f = f.clone();
        f[at] = b;
        f
    };
    for (at, b) in [(14, 0x4f), (14, 0x44), (20, 0x20), (21, 1)] {
        assert_eq!(wants(&odd(at, b)), Wants::Nothing, "{at} {b:#x}");
    }
    // Neither IPv4 nor ARP; somebody else's; a ping, which only the gateway answers.
    assert_eq!(wants(&odd(12, 0x86)), Wants::Nothing);
    for from in [[0, 0, 0, 0], [172, 16, 0, 1], [8, 8, 8, 8]] {
        for f in [&f, &connect] {
            let mut f = f.clone();
            f[26..30].copy_from_slice(&from);
            assert_eq!(wants(&f), Wants::Nothing);
        }
    }
    let mut ping = odd(23, 1);
    assert_eq!(wants(&ping), Wants::Nothing);
    ping[30..34].copy_from_slice(&GUEST_GATEWAY.octets());
    assert_eq!(wants(&ping), Wants::Stack);
    assert_eq!(wants(&introduction()), Wants::Stack);
}

#[test]
fn a_card_keeps_what_does_not_fit_and_drops_what_comes_too_fast() {
    let mut c = Card::new(0).unwrap();
    assert_eq!(c.config().len(), 12);
    assert_eq!(c.features(), FEATURES);
    let m = mem();
    let mut rx = Driver::new(START, 16);
    let mut tx = Driver::new(START + 0x2000, 16);
    c.waiting.push_back(vec![7; 100]);
    c.link.full.store(true, Ordering::SeqCst);
    rx.offer(&m, &[buf(IN, 60, true)]);
    let mut qs = [rx.q.clone(), tx.q.clone()];
    assert!(!c.notify(0, &mut qs, &m).unwrap());
    assert_eq!(c.waiting.len(), 1, "half a frame is no frame");
    assert!(!c.link.full.load(Ordering::SeqCst), "there is room again");
    rx.offer(&m, &[buf(IN + 0x100, 60, true)]);
    assert!(c.notify(0, &mut qs, &m).unwrap());
    assert_eq!(rx.answers(&m), [(0, 60), (1, 52)]);
    // The guest's frames wait for the stack, but not without end; an empty one is none.
    m.put(OUT, &[1; 64]).unwrap();
    for i in 0..WAITING as u32 + 10 {
        tx.offer(&m, &[buf(OUT, if i == 0 { 12 } else { 64 }, false)]);
        assert!(c.notify(1, &mut qs, &m).unwrap());
    }
    assert_eq!(lock(&c.link.sent).len(), WAITING);
    // A whole queue of buffers without room will never have any.
    c.waiting.push_back(vec![7; 100]);
    for _ in 0..16 {
        rx.offer(&m, &[buf(IN, 60, false)]);
    }
    let e = c.notify(0, &mut qs, &m).unwrap_err();
    assert_eq!(e.to_string(), "a whole queue of buffers with 0 bytes");
    tx.offer(&m, &[buf(OUT, (HEADER + ETHERNET + MTU + 1) as u32, false)]);
    assert!(c.notify(1, &mut qs, &m).is_err());
}

#[test]
fn a_flood_of_silent_clients_ends_with_the_flows() {
    let g = guest(false, true);
    let mut all: Vec<TcpStream> = (0..60).map(|_| connect(g.ports[0])).collect();
    g.ask.send(Ask::Echo(80)).unwrap();
    // Eight are served at a time; the others are refused, never left hanging.
    let mut served = 0;
    for c in &mut all {
        let _ = c.write_all(b"?");
        let _ = c.shutdown(Shutdown::Write);
    }
    for c in &mut all {
        let mut b = Vec::new();
        served += usize::from(c.read_to_end(&mut b).is_ok() && b == b"?");
    }
    assert!((1..=60).contains(&served), "{served}");
    until("the flows are over", || {
        g.ask.send(Ask::Echo(80)).ok()?;
        let mut c = connect(g.ports[0]);
        c.write_all(b"!").ok()?;
        c.shutdown(Shutdown::Write).ok()?;
        let mut b = Vec::new();
        (c.read_to_end(&mut b).is_ok() && b == b"!").then_some(())
    });
}

/// The guest hears of every end, even one that came while it took no frames.
#[test]
fn a_reset_waits_until_there_is_room_for_it() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, l.local_addr().unwrap().port());
    let mut s = Bench::new(true);
    let (tell, told) = channel();
    s.guest.ask.send(Ask::Fetch(at, b"x".into(), tell)).unwrap();
    s.until("a connection", |s| s.flows.iter().any(|f| !f.waits()));
    let far = l.accept().unwrap().0;
    s.until("what the guest sends", |_| {
        ready(far.as_raw_fd(), libc::POLLIN, Duration::ZERO)
    });
    // The guest takes nothing, the card is full, and the other side gone.
    let queue = s.stack.dev.hold().regs().queues[0].clone();
    {
        let mut d = lock(&s.stack.dev);
        d.set_queue(0, &Queue::default());
        d.dev.waiting.resize(WAITING, vec![0; 60]);
    }
    cut(far);
    s.until("the end of the host's side", |s| s.flows[0].host.is_none());
    for _ in 0..20 {
        step(&mut s.stack);
    }
    assert!(told.try_recv().is_err(), "the guest can't know yet");
    assert_eq!(s.stack.flows.len(), 1);
    // Asked anew from the same port, nothing changes: the guest is to hear of the reset first.
    let port = s.stack.flows[0].out.unwrap().0;
    s.stack.take(syn(at, port));
    assert!(s.stack.cable.rx.is_empty() && s.stack.dialing.is_empty());
    {
        let mut d = lock(&s.stack.dev);
        d.set_queue(0, &queue);
        d.dev.waiting.clear();
    }
    s.answer("the guest hears of it", &told);
    s.until("nothing is left", |s| s.flows.is_empty());
    assert_eq!(s.stack.socks.iter().count(), 0);
}

#[test]
fn a_client_that_reads_slowly_still_gets_everything() {
    let mut s = Bench::new(false);
    s.guest.ask.send(Ask::Echo(80)).unwrap();
    let mut c = connect(s.guest.ports[0]);
    s.until("a connection", |s| s.flows.iter().any(|f| !f.waits()));
    // The way to the client is full already; what the guest says comes after that, and then its goodbye.
    let Some(Far::Tcp(host)) = &s.stack.flows[0].host else {
        panic!("a client is one of this machine's")
    };
    let mut host = host.try_clone().unwrap();
    buffer(&host, libc::SO_SNDBUF);
    buffer(&c, libc::SO_RCVBUF);
    let (mut before, mut full) = (0, 0);
    while full < 50 {
        match host.write(&[0; 10_000]) {
            Ok(n) => (before, full) = (before + n, 0),
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::WouldBlock);
                full += 1;
                sleep(Duration::from_millis(1));
            }
        }
    }
    drop(host);
    let data: Vec<u8> = (0..150_000u32).map(|i| (i >> 5) as u8).collect();
    c.write_all(&data).unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    s.until("the guest's goodbye", |s| s.flows[0].rest.len() > 100_000);
    // smoltcp forgets the connection after ten seconds.
    s.stack.born -= Duration::from_secs(11);
    for _ in 0..20 {
        step(&mut s.stack);
    }
    assert_eq!(s.stack.flows.len(), 1);
    let t = std::thread::spawn(move || {
        let mut got = Vec::new();
        c.read_to_end(&mut got).unwrap();
        got
    });
    s.until("nothing is left", |s| s.flows.is_empty());
    let got = t.join().unwrap();
    assert!(got[before..] == data, "{} of {}", got.len(), before + data.len());
}

#[test]
fn a_guest_that_reads_again_is_heard_even_if_its_word_is_lost() {
    const ALL: usize = 1_500_000; // more than the buffers on the way
    let mut s = Bench::new(false);
    let ((go, wait), (tell, told)) = (channel(), channel());
    s.guest.ask.send(Ask::Listen(80, wait, tell)).unwrap();
    let port = s.guest.ports[0];
    let t = std::thread::spawn(move || {
        let mut c = connect(port);
        c.write_all(&vec![5; ALL]).unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        // Its end is the guest's, too.
        assert_eq!(c.read(&mut [0; 1]).unwrap(), 0);
    });
    let full = |s: &Stack| {
        let mut all = s.flows.iter().map(|f| s.socks.get::<tcp::Socket>(f.guest));
        all.any(|t| t.send_queue() == t.send_capacity())
    };
    s.until("the guest's side is full", full);
    for _ in 0..200 {
        step(&mut s.stack);
        sleep(Duration::from_micros(200));
    }
    // It reads all it has, says so, and nobody hears it.
    go.send(()).unwrap();
    let sent = s.guest.link.clone();
    until("it says so", || (!lock(&sent.sent).is_empty()).then_some(()));
    sleep(Duration::from_millis(20));
    lock(&sent.sent).clear();
    assert!(s.answer("everything", &told) == vec![5; ALL]);
    s.until("nothing is left", |s| s.flows.is_empty());
    t.join().unwrap();
}

#[test]
fn a_datagrams_socket_that_is_no_good_any_more_is_replaced() {
    let far = UdpSocket::bind("127.0.0.1:0").unwrap();
    far.set_read_timeout(Some(LIMIT)).unwrap();
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, far.local_addr().unwrap().port());
    let (dev, _, setup) = rig(true);
    let mut s = Stack::new(dev, setup).unwrap();
    let key = (5000, at);
    // As much as the link carries goes out in one piece.
    let mut b = vec![0; MTU];
    s.send(key, &vec![1; LARGEST_DATAGRAM]);
    assert_eq!(far.recv_from(&mut b).unwrap().0, LARGEST_DATAGRAM);
    // More than any datagram holds is lost alone.
    s.send(key, &vec![1; 70_000]);
    assert!(s.udp.contains_key(&key));
    // SAFETY: an open socket.
    unsafe { libc::shutdown(s.udp[&key].0.as_raw_fd(), libc::SHUT_WR) };
    s.send(key, b"lost");
    assert!(!s.udp.contains_key(&key));
    s.send(key, b"again");
    let n = far.recv_from(&mut b).unwrap().0;
    assert_eq!(&b[..n], b"again");
}

// ---- network groups ----------------------------------------------------------------------------

/// The `k`th backend of a group: its VM's vsock is at `vsock`.
fn backend(k: u8, vsock: &Path) -> Backend {
    Backend {
        at: SocketAddrV4::new([172, 16, 1, k].into(), GAME_PORT),
        vsock: vsock.into(),
    }
}

/// What stands for the program of a backend's VM.
struct Other {
    l: UnixListener,
    path: std::path::PathBuf,
}

impl Other {
    fn new(dir: &Path, name: &str) -> Other {
        let path = dir.join(name);
        let l = UnixListener::bind(&path).unwrap();
        l.set_nonblocking(true).unwrap();
        Other { l, path }
    }
    /// The next proxy that comes for its guest's game port.
    fn next(&self) -> Option<UnixStream> {
        let mut c = self.l.accept().ok()?.0;
        c.set_nonblocking(false).unwrap();
        let _ = c.set_read_timeout(Some(LIMIT)); // it may be gone again: macOS won't have it then
        let mut b = [0; GAME.len()];
        c.read_exact(&mut b).unwrap();
        assert_eq!(b, GAME.as_bytes());
        Some(c)
    }
}

/// A guest whose VM is reached at `path`, as `program` has it.
fn reachable(g: &Guest, path: &Path) {
    let v = Virtio::new(Vsock::default(), Arc::new(mem()), Arc::new(Lines::default()), 1);
    let (net, l) = (g.link.clone(), UnixListener::bind(path).unwrap());
    std::thread::spawn(move || vsock::serve(&Arc::new(Mutex::new(v)), &net, &l));
}

#[test]
fn a_proxy_reaches_the_game_port_of_its_backends_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let at = server();
    let [a, b] = ["a", "b"].map(|n| dir.path().join(n));
    let game = guest(false, false);
    game.ask.send(Ask::Echo(GAME_PORT)).unwrap();
    game.ask.send(Ask::Echo(80)).unwrap();
    reachable(&game, &a);
    let big: Vec<u8> = (0..3_000_000u32).map(|i| ((i * 7) >> 3) as u8).collect();
    for egress in [false, true] {
        let proxy = guest(egress, false);
        let (one, two) = (backend(1, &a), backend(2, &b));
        assert_eq!(proxy.fetch(one.at, b"early"), None, "it isn't one yet");
        proxy.link.reach(vec![one.clone(), two.clone()]);
        assert_eq!(proxy.fetch(one.at, b"hello").unwrap(), b"hello");
        assert!(
            proxy.fetch(one.at, &big).unwrap() == big,
            "more than any buffer holds"
        );
        // Its other ports, another place in the group, a VM that is gone, the VM's own address, the gateway,
        // and this machine, unless it has egress (and this isn't off limits here).
        let other = SocketAddrV4::new(*one.at.ip(), 80);
        let none = SocketAddrV4::new([172, 16, 1, 3].into(), GAME_PORT);
        let gateway = SocketAddrV4::new(GUEST_GATEWAY, GAME_PORT);
        for to in [other, none, two.at, gateway] {
            assert_eq!(proxy.fetch(to, b"x"), None, "{to}");
        }
        assert_eq!(proxy.fetch(at, b"abc").is_some(), egress);
        // The backend doesn't reach the proxy, whose port is one of the same kind.
        proxy.ask.send(Ask::Echo(GAME_PORT)).unwrap();
        assert_eq!(game.fetch(one.at, b"x"), None);
        // Nor is it reached by anybody who isn't told of it any more.
        proxy.link.reach(vec![]);
        assert_eq!(proxy.fetch(one.at, b"late"), None);
    }
}

#[test]
fn a_connection_lives_as_long_as_its_backend_is_in_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|n| Other::new(dir.path(), n));
    let list = |v: &[(u8, &Other)]| -> Vec<Backend> { v.iter().map(|(k, o)| backend(*k, &o.path)).collect() };
    let at = |k| backend(k, Path::new("")).at;
    let mut s = Bench::new(true);
    s.stack.reach(list(&[(1, &a), (2, &b)]));
    let far = TcpListener::bind("127.0.0.1:0").unwrap();
    let out = SocketAddrV4::new(Ipv4Addr::LOCALHOST, far.local_addr().unwrap().port());
    let told = [at(1), at(2), out].map(|to| {
        let (tell, told) = channel();
        s.guest.ask.send(Ask::Fetch(to, b"?".into(), tell)).unwrap();
        told
    });
    s.until("three connections", |s| {
        s.flows.iter().filter(|f| !f.waits()).count() == 3
    });
    let mut one = a.next().unwrap();
    let mut two = b.next().unwrap();
    let mut web = far.accept().unwrap().0;
    one.write_all(b"half of").unwrap();
    s.until("the guest's words", |_| {
        [one.as_raw_fd(), two.as_raw_fd(), web.as_raw_fd()]
            .iter()
            .all(|fd| ready(*fd, libc::POLLIN, Duration::ZERO))
    });
    // The first one's place is another VM's now, say after a reset; one more joined; the second one stays.
    s.stack.reach(list(&[(2, &b), (1, &c), (3, &a)]));
    let got = s.answer("its guest hears of the end", &told[0]).unwrap();
    assert!(b"half of".starts_with(&got));
    let mut rest = Vec::new();
    // The end is a reset where the stack hadn't read all of `half of` yet. The guest's words come before it.
    if let Err(e) = one.read_to_end(&mut rest) {
        assert_eq!(e.kind(), ErrorKind::ConnectionReset, "{e}");
    }
    assert_eq!(rest, b"?", "so does the old backend");
    s.until("two connections", |s| s.flows.len() == 2);
    two.write_all(b"on").unwrap();
    web.write_all(b"line").unwrap();
    drop((two, web));
    for (t, words) in told[1..].iter().zip([&b"on"[..], b"line"]) {
        assert_eq!(s.answer("an answer", t).unwrap(), words);
    }
    s.until("no connection", |s| s.flows.is_empty());
    // One that was just being made ends as well: the guest is refused.
    s.stack.room();
    s.stack.take(syn(at(1), 7000));
    s.stack.take(syn(at(3), 7001));
    assert_eq!(s.stack.dialing.len(), 2);
    s.stack.reach(list(&[(3, &a)]));
    assert_eq!(s.stack.dialing.len(), 1);
    s.stack.poll();
    assert_eq!(resets(&s.stack), [(7000 % 256) as u8]);
    assert_eq!(c.next().unwrap().read(&mut [0; 1]).unwrap(), 0);
}

#[test]
fn a_proxy_that_leaves_ends_the_backends_side() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Bench::new(false);
    s.guest.ask.send(Ask::Echo(GAME_PORT)).unwrap();
    for _ in 0..6 {
        let (mut c, other) = UnixStream::pair().unwrap();
        s.stack.link.join(other);
        c.set_nonblocking(true).unwrap();
        let end = Instant::now() + LIMIT;
        while s.stack.flows.iter().all(|f| !f.stuck) {
            let _ = c.write(&[1; 60_000]);
            step(&mut s.stack);
            assert!(Instant::now() < end, "the echo never gets stuck");
        }
        drop(c);
        s.until("the proxy's connection is over", |s| s.flows.is_empty());
    }
    // One whose guest doesn't listen any more hangs up.
    s.guest.ask.send(Ask::Reset).unwrap();
    let (mut c, other) = UnixStream::pair().unwrap();
    s.stack.link.join(other);
    s.until("the end", |_| ready(c.as_raw_fd(), libc::POLLIN, Duration::ZERO));
    assert_eq!(c.read(&mut [0; 1]).unwrap(), 0);
    // A file that nobody listens at, and none, are nobody's game port.
    let old = dir.path().join("old");
    drop(UnixListener::bind(&old).unwrap());
    // A program that another test started just now may hold it a moment longer.
    until("nobody listens", || UnixStream::connect(&old).err());
    for p in [&old, &dir.path().join("none")] {
        s.stack.reach(vec![backend(1, p)]);
        s.stack.take(syn(backend(1, p).at, 7000));
        assert!(s.stack.dialing.is_empty());
    }
}
