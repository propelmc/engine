use super::*;
use crate::device::testkit::Lines;
use crate::queue::testkit::{Driver, START, buf, mem};
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

const DATA: u64 = START + 0x1_0000;

/// A guest's driver, with `size` bytes in each of its eight receive buffers.
struct Guest {
    dev: Shared,
    m: Arc<GuestMem>,
    rx: Driver,
    tx: Driver,
    size: u32,
    offered: HashMap<u16, u64>,
}

/// The network of a guest that has none.
fn nobody() -> Arc<Link> {
    crate::net::Card::new(0).unwrap().link()
}

impl Guest {
    fn new(size: u32) -> Guest {
        let m = Arc::new(mem());
        let v = Virtio::new(Vsock::default(), m.clone(), Arc::new(Lines::default()), 1);
        let mut g = Guest {
            dev: Arc::new(Mutex::new(v)),
            rx: Driver::new(START, 8),
            tx: Driver::new(START + 0x2000, 8),
            m,
            size,
            offered: HashMap::new(),
        };
        {
            let mut d = lock(&g.dev);
            d.set_queue(RX, &g.rx.q);
            d.set_queue(TX, &g.tx.q);
        }
        for i in 0..8 {
            g.offer(DATA + i * 0x1000);
        }
        g
    }
    fn offer(&mut self, at: u64) {
        let h = self.rx.offer(&self.m, &[buf(at, self.size, true)]);
        self.offered.insert(h, at);
    }
    fn ring(&self, q: usize) {
        lock(&self.dev).with(|v, qs, m| v.notify(q, qs, m));
    }
    /// The next packet from the host.
    fn hear(&mut self) -> (Header, Vec<u8>) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            // One at a time, so that nothing gets lost.
            let used: u16 = self.m.read(self.rx.q.used + 2).unwrap();
            if self.rx.seen != used {
                let e = self.rx.q.used + 4 + 8 * u64::from(self.rx.seen % 8);
                let (h, n): (u32, u32) = (self.m.read(e).unwrap(), self.m.read(e + 4).unwrap());
                self.rx.seen = self.rx.seen.wrapping_add(1);
                let at = self.offered[&(h as u16)];
                let mut b = vec![0; n as usize];
                self.m.get(at, &mut b).unwrap();
                self.offer(at);
                self.ring(RX);
                let head = Header::parse(&b).unwrap();
                assert_eq!(head.len as usize, b.len() - HEADER);
                return (head, b.split_off(HEADER));
            }
            assert!(Instant::now() < end, "the host says nothing");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn quiet(&self) -> bool {
        self.m.read::<u16>(self.rx.q.used + 2).unwrap() == self.rx.seen
    }
    fn say(&mut self, h: Header, data: &[u8]) {
        let mut b = h.encode();
        b.extend(data);
        self.m.put(DATA + 0x2_0000, &b).unwrap();
        let bufs = [
            buf(DATA + 0x2_0000, HEADER as u32, false),
            buf(DATA + 0x2_0000 + HEADER as u64, data.len() as u32, false),
        ];
        self.tx.offer(&self.m, &bufs[..1 + usize::from(!data.is_empty())]);
        self.ring(TX);
    }
    /// Answers `to`, with room for `credit` bytes.
    fn answer(&mut self, to: Header, op: u16, flags: u32, credit: u32, taken: u32, data: &[u8]) {
        let h = Header {
            src: to.dst,
            dst: to.src,
            len: data.len() as u32,
            op,
            flags,
            credit,
            taken,
        };
        self.say(h, data);
    }
    /// A client connected to guest port 52.
    fn connected(&mut self, credit: u32) -> (UnixStream, Header) {
        let (mut c, s) = UnixStream::pair().unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let d = self.dev.clone();
        std::thread::spawn(move || client(&d, &nobody(), s));
        c.write_all(b"CONNECT 52\n").unwrap();
        let (h, _) = self.hear();
        assert_eq!((h.op, h.dst, h.credit), (REQUEST, 52, CREDIT));
        self.answer(h, RESPONSE, 0, credit, 0, &[]);
        let mut line = String::new();
        BufReader::new(c.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, format!("OK {}\n", h.src));
        (c, h)
    }
}

#[test]
fn a_client_talks_to_the_guest_until_either_hangs_up() {
    let mut g = Guest::new(4096);
    let (mut c, h) = g.connected(1 << 16);
    c.write_all(b"ping").unwrap();
    let (p, d) = g.hear();
    assert_eq!((p.op, p.src, p.dst, &d[..]), (RW, h.src, 52, &b"ping"[..]));
    g.answer(h, RW, 0, 1 << 16, 4, b"pong");
    let mut b = [0; 4];
    c.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"pong");
    g.answer(h, CREDIT_REQUEST, 0, 1 << 16, 4, &[]);
    // The client took them, which counts a moment later.
    let mut p = g.hear().0;
    while p.taken != 4 {
        assert_eq!((p.op, p.taken), (CREDIT_UPDATE, 0));
        g.answer(h, CREDIT_REQUEST, 0, 1 << 16, 4, &[]);
        p = g.hear().0;
    }
    // The guest hangs up: what it said before still arrives.
    g.answer(h, RW, 0, 1 << 16, 4, b"bye");
    g.answer(h, SHUTDOWN, 2, 1 << 16, 4, &[]);
    assert!(g.quiet(), "half a goodbye ends nothing");
    g.answer(h, SHUTDOWN, 1, 1 << 16, 4, &[]);
    assert_eq!(g.hear().0.op, RST);
    let mut rest = String::new();
    c.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "bye");
    // A client that hangs up.
    let (c, h) = g.connected(1 << 16);
    drop(c);
    let (p, _) = g.hear();
    assert_eq!((p.op, p.flags, p.src), (SHUTDOWN, BOTH, h.src));
    g.answer(h, RST, 0, 0, 0, &[]);
    assert!(lock(&g.dev).dev.conns.is_empty());
}

#[test]
fn nobody_listens() {
    let mut g = Guest::new(4096);
    let (mut c, s) = UnixStream::pair().unwrap();
    let d = g.dev.clone();
    std::thread::spawn(move || client(&d, &nobody(), s));
    c.write_all(b"CONNECT 9\n").unwrap();
    let (h, _) = g.hear();
    g.answer(h, RST, 0, 0, 0, &[]);
    let mut all = vec![];
    c.read_to_end(&mut all).unwrap();
    assert_eq!(all, b"");
    // Whatever doesn't ask for a port the right way.
    for line in [
        "CONNECT x\n",
        "HELLO 52\n",
        "CONNECT 11111111111111111111111111111111111111\n",
    ] {
        let (mut c, s) = UnixStream::pair().unwrap();
        c.write_all(line.as_bytes()).unwrap();
        client(&g.dev, &nobody(), s);
        assert_eq!(c.read(&mut [0; 1]).unwrap_or(0), 0, "{line}");
    }
    assert!(g.quiet());
}

#[test]
fn no_side_sends_more_than_the_other_has_room_for() {
    // Buffers smaller than a piece: it arrives in several.
    let mut g = Guest::new(HEADER as u32 + 100);
    let (mut c, h) = g.connected(250);
    c.write_all(&[5; 400]).unwrap();
    let mut got = 0;
    while got < 250 {
        let (p, d) = g.hear();
        assert_eq!(p.op, RW);
        assert!(d.len() <= 100);
        got += d.len();
    }
    assert_eq!(got, 250);
    std::thread::sleep(Duration::from_millis(30));
    assert!(g.quiet(), "the guest has no room left");
    g.answer(h, CREDIT_UPDATE, 0, 250, 250, &[]);
    while got < 400 {
        got += g.hear().1.len();
    }
    assert_eq!(got, 400);
    // The guest hears of the room its client made, well before it runs out.
    let mut b = vec![0; 1000];
    for _ in 0..100 {
        g.answer(h, RW, 0, 250, 400, &[1; 1000]);
        c.read_exact(&mut b).unwrap();
    }
    let (p, _) = g.hear();
    assert_eq!(p.op, CREDIT_UPDATE);
    assert!(p.taken > CREDIT / 4 && p.taken <= 100_000, "{}", p.taken);
    // One that doesn't care loses the connection. The client's socket takes some of it too (200 kB
    // on Linux), though the client reads nothing.
    let (_c, h) = g.connected(250);
    for _ in 0..20 {
        g.answer(h, RW, 0, 250, 0, &[1; 50_000]);
    }
    while g.hear().0.op != RST {}
    assert!(!lock(&g.dev).dev.conns.contains_key(&(h.src, 52)));
}

#[test]
fn the_guest_opens_nothing_and_cannot_flood_the_host() {
    let mut g = Guest::new(4096);
    let ask = Header {
        src: 1000,
        dst: 80,
        len: 0,
        op: REQUEST,
        flags: 0,
        credit: 1,
        taken: 0,
    };
    g.say(ask, &[]);
    let (h, _) = g.hear();
    assert_eq!((h.op, h.src, h.dst), (RST, 80, 1000));
    // Without a buffer to answer into, its packets wait after a while.
    g.rx.seen = g.m.read(g.rx.q.used + 2).unwrap();
    for _ in 0..3000 {
        g.say(ask, &[]);
    }
    let d = lock(&g.dev);
    assert_eq!(d.dev.pending.len(), WAITING);
    assert!(!d.stopped());
}

#[test]
fn packets_that_make_no_sense_stop_the_device() {
    let mut g = Guest::new(4096);
    g.m.put(DATA + 0x2_0000, &[0; 64]).unwrap();
    g.tx.offer(&g.m, &[buf(DATA + 0x2_0000, 20, false)]);
    g.ring(TX);
    assert!(lock(&g.dev).stopped());
    let mut g = Guest::new(4096);
    let h = Header {
        src: 1,
        dst: 1,
        len: 9,
        op: RW,
        flags: 0,
        credit: 0,
        taken: 0,
    };
    g.say(h, b"four");
    assert!(lock(&g.dev).stopped());
    // Receive buffers without room for a header.
    let g = Guest::new(HEADER as u32 - 1);
    change(&g.dev, |v| v.open(1));
    assert!(lock(&g.dev).stopped());
    // It has no connections then, and gets no new ones.
    assert!(lock(&g.dev).dev.conns.is_empty());
    let (mut c, s) = UnixStream::pair().unwrap();
    c.write_all(b"CONNECT 52\n").unwrap();
    client(&g.dev, &nobody(), s);
    assert_eq!(c.read(&mut [0; 1]).unwrap(), 0);
}

#[test]
fn empty_packets_and_endless_credit_cost_nothing() {
    let mut g = Guest::new(4096);
    let (mut c, h) = g.connected(u32::MAX);
    for _ in 0..5000 {
        g.answer(h, RW, 0, u32::MAX, 0, &[]);
    }
    assert!(
        lock(&lock(&g.dev).dev.conns[&(h.src, 52)].line.now)
            .out
            .is_empty()
    );
    // It says it takes all there is, but offers no buffers: from then on the client waits.
    c.set_nonblocking(true).unwrap();
    let end = Instant::now() + Duration::from_millis(300);
    while Instant::now() < end {
        let _ = c.write(&[7; 60_000]);
    }
    let held = |g: &Guest| {
        lock(&g.dev)
            .dev
            .pending
            .iter()
            .map(|p| p.data.len())
            .sum::<usize>()
    };
    assert_eq!(held(&g), CREDIT as usize);
    // Its connection's end is the end of all that.
    g.answer(h, RST, 0, 0, 0, &[]);
    assert_eq!(held(&g), 0);
}

#[test]
fn clients_that_leave_early_leave_nothing_behind() {
    let mut g = Guest::new(4096);
    let leave = |g: &Guest| {
        let (mut c, s) = UnixStream::pair().unwrap();
        let d = g.dev.clone();
        c.write_all(b"CONNECT 52\n").unwrap();
        (c, std::thread::spawn(move || client(&d, &nobody(), s)))
    };
    // The guest heard of it, and doesn't answer.
    let (c, t) = leave(&g);
    let (h, _) = g.hear();
    drop(c);
    t.join().unwrap();
    let (p, _) = g.hear();
    assert_eq!((p.op, p.src), (RST, h.src));
    // It takes no packets at all: it never hears of them.
    while g.rx.seen != g.m.read::<u16>(g.rx.q.avail + 2).unwrap() {
        g.rx.seen = g.rx.seen.wrapping_add(1);
        lock(&g.dev).with(|v, qs, m| {
            v.say((0, 0), RST, 0);
            v.notify(RX, qs, m)
        });
    }
    let all: Vec<_> = (0..20).map(|_| leave(&g)).collect();
    for (c, t) in all {
        drop(c);
        t.join().unwrap();
    }
    let d = lock(&g.dev);
    assert!(d.dev.conns.is_empty() && d.dev.pending.is_empty());
}

#[test]
fn a_driver_that_starts_again_has_no_connections() {
    use crate::device::Mmio;
    let mut g = Guest::new(4096);
    let (mut c, h) = g.connected(1 << 16);
    g.answer(h, RW, 0, 1 << 16, 0, b"last words");
    g.dev.write(0x70, 0);
    let mut all = String::new();
    c.read_to_string(&mut all).unwrap();
    assert_eq!(all, "last words");
    assert!(lock(&g.dev).dev.conns.is_empty());
    assert_ne!(Vsock::new().unwrap().last_port, Vsock::new().unwrap().last_port);
}

#[test]
fn a_restored_guest_hears_that_its_connections_are_gone() {
    let m = mem();
    let mut e = Driver::new(START, 8);
    let mut v = Vsock::default();
    let mut rx = Driver::new(START + 0x2000, 8);
    rx.offer(&m, &[buf(DATA + 0x1000, 4096, true)]);
    let mut qs = vec![rx.q.clone(), Queue::default(), e.q.clone()];
    // Not yet: the driver has offered nothing. As soon as it does.
    assert!(!v.restored(&mut qs, &m).unwrap());
    let h = e.offer(&m, &[buf(DATA, 4, true)]);
    m.put(DATA, &[9; 4]).unwrap();
    assert!(v.notify(2, &mut qs, &m).unwrap());
    assert_eq!(e.answers(&m), [(h, 4)]);
    assert_eq!(m.read::<u32>(DATA).unwrap(), 0);
    // A new connection waits until the guest is through with the old ones.
    v.open(52);
    for q in [RX, TX, 2] {
        assert!(!v.notify(q, &mut qs, &m).unwrap());
    }
    assert_eq!(rx.answers(&m), []);
    e.offer(&m, &[buf(DATA, 4, true)]);
    assert!(v.notify(2, &mut qs, &m).unwrap());
    assert_eq!(rx.answers(&m), [(0, HEADER as u32)]);
    assert_eq!(e.answers(&m), [], "told only once");
    // A driver that starts anew has none to hear of.
    v.restored(&mut qs, &m).unwrap();
    v.reset();
    assert_eq!(v.old, Old::Known);
    assert_eq!(v.config(), 3u64.to_le_bytes());
}
