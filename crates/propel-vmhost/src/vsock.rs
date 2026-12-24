//! The guest's vsock, on a Unix socket of the host, the way Firecracker does it: a client connects,
//! says `CONNECT <port>\n` and gets `OK <host port>\n` once a program in the guest has accepted. One that
//! says [`GAME`] instead is another VM's program, and is handed to the network ([`Link::join`]).
//!
//! Connections only go this way: the guest never opens one (it is reset). What holds whatever the
//! guest does:
//!
//! - **A connection holds no more than [`CREDIT`] bytes each way.** A guest that sends more than that
//!   before its client took it loses the connection; one that says it takes more than that gets no
//!   more until it has taken what waits for it.
//! - **A connection ends** when the guest ends it, or its client leaves: at once if the guest hadn't
//!   accepted yet, else when the guest took what was sent and agrees, for which it has [`LAST`].
//! - **All of them end** when the driver starts again or breaks the rules.
//!
//! A snapshot keeps no connection. A VM that starts from one tells its guest that they are all gone
//! (`TRANSPORT_RESET`), and counts its own ports from another number than its siblings. New ones wait
//! until the guest is through with that: Linux ends every connection it has at that moment, one that
//! just came included.

use crate::device::{Device, Virtio};
use crate::mem::{Bad, GuestMem};
use crate::net::{GAME, Link};
use crate::queue::Queue;
use crate::{lock, ready, wait_while};
use propel_proto::guest::GUEST_CID;
use propel_proto::vsock::{decode_connect, encode_connect_reply, read_handshake_line};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const HOST_CID: u64 = 2;
const HEADER: usize = 44;
const STREAM: u16 = 1;
/// How much either side may send before the other has taken it.
const CREDIT: u32 = 256 << 10;
/// How long the guest has for what a client that left sent it; and how often a thread that waits for
/// the guest looks whether its client is still there.
const LAST: Duration = Duration::from_secs(60);
const LOOK: Duration = Duration::from_millis(200);
/// The largest packet either side sends (Linux's own limit).
const LARGEST: usize = 64 << 10;
/// Packets waiting for the guest's buffers; beyond it the guest's own packets wait too, so that
/// it can't make the host queue up answers without end.
const WAITING: usize = 1024;

const REQUEST: u16 = 1;
const RESPONSE: u16 = 2;
const RST: u16 = 3;
const SHUTDOWN: u16 = 4;
const RW: u16 = 5;
const CREDIT_UPDATE: u16 = 6;
const CREDIT_REQUEST: u16 = 7;
/// [`SHUTDOWN`]'s flags: it receives no more, it sends no more.
const BOTH: u32 = 3;

/// Which queue is which: for the guest, from the guest, events.
const RX: usize = 0;
const TX: usize = 1;

/// A connection: the host's port, the guest's port.
type Key = (u32, u32);

/// A packet's header, in its order on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    src: u32,
    dst: u32,
    len: u32,
    op: u16,
    flags: u32,
    credit: u32,
    taken: u32,
}

impl Header {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(HEADER);
        b.extend(HOST_CID.to_le_bytes());
        b.extend(u64::from(GUEST_CID).to_le_bytes());
        b.extend(self.src.to_le_bytes());
        b.extend(self.dst.to_le_bytes());
        b.extend(self.len.to_le_bytes());
        b.extend(STREAM.to_le_bytes());
        b.extend(self.op.to_le_bytes());
        b.extend(self.flags.to_le_bytes());
        b.extend(self.credit.to_le_bytes());
        b.extend(self.taken.to_le_bytes());
        b
    }

    fn parse(b: &[u8]) -> Result<Header, Bad> {
        if b.len() < HEADER {
            return Err(Bad(format!("a vsock packet of {} bytes", b.len())));
        }
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        Ok(Header {
            src: u32_at(16),
            dst: u32_at(20),
            len: u32_at(24),
            op: u16::from_le_bytes([b[30], b[31]]),
            flags: u32_at(32),
            credit: u32_at(36),
            taken: u32_at(40),
        })
    }
}

/// A packet for the guest. Its header is written as it leaves: the credit is what counts then.
#[derive(Debug)]
struct Packet {
    key: Key,
    op: u16,
    flags: u32,
    data: Vec<u8>,
}

/// What the device and a client's two threads share of a connection.
#[derive(Debug, Default)]
struct Line {
    now: Mutex<Now>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Now {
    /// The guest accepted; the connection is over.
    open: bool,
    gone: bool,
    /// What the guest sent and the client's writer hasn't fetched yet.
    out: Vec<u8>,
    /// Bytes sent to the guest, and what it said last: how many it has room for, how many it took.
    sent: u32,
    credit: u32,
    taken: u32,
    /// Bytes that wait for the guest's buffers.
    waiting: u32,
}

impl Now {
    /// How many more bytes there is room for on the way to the guest.
    fn room(&self) -> usize {
        let on_the_way = self.sent.wrapping_sub(self.taken);
        let guest = self.credit.saturating_sub(on_the_way);
        guest.min(CREDIT.saturating_sub(self.waiting)) as usize
    }
}

impl Line {
    fn change(&self, f: impl FnOnce(&mut Now)) {
        f(&mut lock(&self.now));
        self.changed.notify_all();
    }

    /// Waits for as long as `f` says, up to `most`.
    fn wait(&self, most: Duration, f: impl FnMut(&mut Now) -> bool) -> MutexGuard<'_, Now> {
        wait_while(&self.changed, lock(&self.now), most, f)
    }
}

#[derive(Debug)]
struct Conn {
    line: Arc<Line>,
    /// Bytes the guest sent, those the client took, and the last such number the guest was told.
    received: u32,
    taken: u32,
    told: u32,
    /// The [`SHUTDOWN`] flags the guest sent so far.
    shut: u32,
}

#[derive(Debug, Default)]
pub struct Vsock {
    conns: HashMap<Key, Conn>,
    pending: VecDeque<Packet>,
    last_port: u32,
    old: Old,
}

/// What a guest from a snapshot knows of the connections it had there, all of which are gone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Old {
    /// That they are, or it had none.
    #[default]
    Known,
    /// Nothing yet.
    Untold,
    /// It is told, but may still be ending them. It offers the event's buffer anew once it has: then its
    /// count of offers is no longer this one ([`Queue::offered`]).
    Told(u16),
}

impl Vsock {
    pub fn new() -> std::io::Result<Vsock> {
        let mut b = [0; 4];
        crate::rng::random(&mut b)?;
        Ok(Vsock {
            last_port: u32::from_le_bytes(b),
            ..Vsock::default()
        })
    }

    /// Ends connection `key`, if it is still there. `tell` the guest, unless it never heard of it.
    fn end(&mut self, key: Key, tell: bool) {
        if let Some(c) = self.conns.remove(&key) {
            c.line.change(|n| n.gone = true);
            let new = self.pending.iter().any(|p| p.key == key && p.op == REQUEST);
            self.pending.retain(|p| p.key != key);
            if tell && !new {
                self.say(key, RST, 0);
            }
        }
    }

    fn say(&mut self, key: Key, op: u16, flags: u32) {
        self.pending.push_back(Packet {
            key,
            op,
            flags,
            data: Vec::new(),
        });
    }

    /// Puts waiting packets into the guest's buffers, a large one into several.
    fn deliver(&mut self, q: &mut Queue, mem: &GuestMem) -> Result<bool, Bad> {
        if self.old != Old::Known {
            return Ok(false);
        }
        let mut any = false;
        while let Some(p) = self.pending.front_mut() {
            let Some(c) = q.pop(mem)? else { break };
            let room = c.room();
            if room < HEADER + usize::from(!p.data.is_empty()) {
                return Err(Bad(format!("a vsock buffer of {room} bytes")));
            }
            let n = p.data.len().min(room - HEADER);
            let conn = self.conns.get_mut(&p.key);
            let h = Header {
                src: p.key.0,
                dst: p.key.1,
                len: n as u32,
                op: p.op,
                flags: p.flags,
                credit: CREDIT,
                taken: conn.map_or(0, |c| {
                    c.told = c.taken;
                    c.taken
                }),
            };
            let mut b = h.encode();
            b.extend(p.data.drain(..n));
            c.write(mem, &b)?;
            q.push(mem, &[(c.head, b.len() as u32)])?;
            any = true;
            let key = p.key;
            if p.data.is_empty() {
                self.pending.pop_front();
            }
            if n > 0
                && let Some(c) = self.conns.get(&key)
            {
                c.line.change(|now| now.waiting -= n as u32);
            }
        }
        Ok(any)
    }

    /// Takes the guest's packets, as long as there is room for what they may lead to.
    fn collect(&mut self, q: &mut Queue, mem: &GuestMem) -> Result<bool, Bad> {
        let mut any = false;
        while self.pending.len() < WAITING {
            let Some(c) = q.pop(mem)? else { break };
            let p = c.read(mem, HEADER + LARGEST)?;
            q.push(mem, &[(c.head, 0)])?;
            any = true;
            let h = Header::parse(&p)?;
            let data = &p[HEADER..];
            let Some(data) = data.get(..h.len as usize) else {
                return Err(Bad(format!(
                    "a vsock packet of {} bytes says {}",
                    data.len(),
                    h.len
                )));
            };
            self.take(h, data);
        }
        Ok(any)
    }

    fn take(&mut self, h: Header, data: &[u8]) {
        let key = (h.dst, h.src);
        let Some(c) = self.conns.get_mut(&key) else {
            if h.op != RST {
                self.say(key, RST, 0);
            }
            return;
        };
        let ends = match h.op {
            RW => {
                c.received = c.received.wrapping_add(data.len() as u32);
                c.received.wrapping_sub(c.taken) > CREDIT
            }
            SHUTDOWN => {
                c.shut |= h.flags;
                c.shut & BOTH == BOTH
            }
            RST => true,
            _ => false,
        };
        c.line.change(|now| {
            (now.credit, now.taken) = (h.credit, h.taken);
            now.open |= h.op == RESPONSE;
            if h.op == RW && !ends {
                now.out.extend(data);
            }
        });
        if ends {
            self.end(key, h.op != RST);
        } else if h.op == CREDIT_REQUEST {
            self.say(key, CREDIT_UPDATE, 0);
        }
    }

    /// Opens a connection to guest port `port`; its key, and what its client's threads need.
    fn open(&mut self, port: u32) -> (Key, Arc<Line>) {
        let key = loop {
            self.last_port = self.last_port.wrapping_add(1);
            let key = (1 << 30 | self.last_port & 0x3fff_ffff, port);
            if !self.conns.contains_key(&key) {
                break key;
            }
        };
        let line = Arc::<Line>::default();
        let c = Conn {
            line: line.clone(),
            received: 0,
            taken: 0,
            told: 0,
            shut: 0,
        };
        self.conns.insert(key, c);
        self.say(key, REQUEST, 0);
        (key, line)
    }

    /// The client took `n` more bytes; the guest hears of it when it starts to run low.
    fn took(&mut self, key: Key, n: usize) {
        if let Some(c) = self.conns.get_mut(&key) {
            c.taken = c.taken.wrapping_add(n as u32);
            if c.taken.wrapping_sub(c.told) > CREDIT / 4 {
                c.told = c.taken;
                self.say(key, CREDIT_UPDATE, 0);
            }
        }
    }
}

impl Device for Vsock {
    const ID: u32 = 19;
    const QUEUES: usize = 3;

    fn config(&self) -> Vec<u8> {
        u64::from(GUEST_CID).to_le_bytes().to_vec()
    }

    fn notify(&mut self, i: usize, queues: &mut [Queue], mem: &GuestMem) -> Result<bool, Bad> {
        let [rx, tx, events] = queues else {
            return Ok(false);
        };
        let mut tell = i > TX && self.tell_old(events, mem)?;
        // Room for the guest is room for the answers to what it sent, and the other way round.
        loop {
            let got = self.collect(tx, mem)?;
            let put = self.deliver(rx, mem)?;
            tell |= put && rx.wants_interrupt(mem)? || got && tx.wants_interrupt(mem)?;
            if !got && !put {
                return Ok(tell);
            }
        }
    }

    fn reset(&mut self) {
        for c in self.conns.drain() {
            c.1.line.change(|n| n.gone = true);
        }
        self.pending.clear();
        self.old = Old::Known;
    }

    fn restored(&mut self, queues: &mut [Queue], mem: &GuestMem) -> Result<bool, Bad> {
        self.old = Old::Untold;
        self.tell_old(&mut queues[2], mem)
    }
}

impl Vsock {
    /// Tells the guest of its [`Old`] connections, a step at a time, on its queue of events.
    fn tell_old(&mut self, q: &mut Queue, mem: &GuestMem) -> Result<bool, Bad> {
        match self.old {
            Old::Known => Ok(false),
            Old::Untold => {
                let Some(c) = q.pop(mem)? else {
                    return Ok(false);
                };
                let n = c.write(mem, &0u32.to_le_bytes())?; // VIRTIO_VSOCK_EVENT_TRANSPORT_RESET
                // Before it is told: it may be done with it at once.
                self.old = Old::Told(q.offered(mem)?);
                q.push(mem, &[(c.head, n as u32)])?;
                Ok(true)
            }
            Old::Told(offered) => {
                if q.offered(mem)? != offered {
                    self.old = Old::Known;
                }
                Ok(false)
            }
        }
    }
}

/// The device, shared with its clients' threads.
pub type Shared = Arc<Mutex<Virtio<Vsock>>>;

/// Changes the device's connections, then hands the guest what that left for it. `None`: the device is
/// stopped, and has none.
fn change<T>(dev: &Shared, f: impl FnOnce(&mut Vsock) -> T) -> Option<T> {
    let mut d = lock(dev);
    if d.stopped() {
        return None;
    }
    let r = f(&mut d.dev);
    if !d.dev.pending.is_empty() {
        d.with(|v, q, m| v.notify(RX, q, m));
    }
    Some(r)
}

/// Accepts clients on `l` for as long as the VM runs, whose network is behind `net`.
pub fn serve(dev: &Shared, net: &Arc<Link>, l: &UnixListener) {
    for c in l.incoming() {
        let Ok(c) = c else {
            // No descriptors left, say: not again right away.
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let (dev, net) = (dev.clone(), net.clone());
        // Without a thread for it the client sees its connection end.
        let _ = crate::small_thread("vsock", move || client(&dev, &net, c));
    }
}

/// One client, from its first line until both sides are done.
fn client(dev: &Shared, net: &Link, mut s: UnixStream) {
    let Ok(Some(line)) = read_handshake_line(&mut s) else {
        return;
    };
    if line == GAME {
        return net.join(s);
    }
    let Ok(port) = decode_connect(&line) else { return };
    let Ok(writer) = s.try_clone() else { return };
    let Some((key, line)) = change(dev, |v| v.open(port)) else {
        return;
    };
    let (d, l) = (dev.clone(), line.clone());
    let writes = crate::small_thread("vsock-out", move || to_client(&d, key, &l, writer));
    if writes.is_ok() && to_guest(dev, key, &line, s) {
        drop(line.wait(LAST, |n| !n.gone));
    }
    change(dev, |v| v.end(key, true));
}

/// Writes what the guest sends, until nothing more comes.
fn to_client(dev: &Shared, key: Key, line: &Line, mut s: UnixStream) {
    let mut greeted = false;
    loop {
        let bytes = {
            let on = |n: &mut Now| !(n.gone || n.open && !(greeted && n.out.is_empty()));
            let mut now = line.wait(Duration::MAX, on);
            if !now.open || greeted && now.out.is_empty() {
                break;
            }
            // Its first line is this side's own.
            if greeted {
                std::mem::take(&mut now.out)
            } else {
                encode_connect_reply(key.0).into_bytes()
            }
        };
        if s.write_all(&bytes).is_err() {
            return; // the client left: its reader sees to the rest
        }
        if std::mem::replace(&mut greeted, true) {
            change(dev, |v| v.took(key, bytes.len()));
        }
    }
    let _ = s.shutdown(std::net::Shutdown::Both);
}

/// Hands the guest what the client sends, until either ends it. True: the client did, and the guest
/// was told.
fn to_guest(dev: &Shared, key: Key, line: &Line, mut s: UnixStream) -> bool {
    let mut b = vec![0; 16 << 10];
    loop {
        let most = {
            let since = Instant::now();
            loop {
                let now = line.wait(LOOK, |n| !(n.gone || n.open && n.room() > 0));
                if now.gone {
                    return false;
                }
                if now.open && now.room() > 0 {
                    break now.room().min(b.len());
                }
                if hung_up(&s) && !(now.open && since.elapsed() < LAST) {
                    return false;
                }
            }
        };
        let n = s.read(&mut b[..most]).unwrap_or(0);
        let data = b[..n].to_vec();
        line.change(|now| {
            now.sent = now.sent.wrapping_add(n as u32);
            now.waiting += n as u32;
        });
        let told = change(dev, |v| {
            if v.conns.contains_key(&key) {
                let (op, flags) = if n > 0 { (RW, 0) } else { (SHUTDOWN, BOTH) };
                v.pending.push_back(Packet { key, op, flags, data });
            }
        });
        if n == 0 || told.is_none() {
            return told.is_some();
        }
    }
}

/// Whether the client did.
fn hung_up(s: &UnixStream) -> bool {
    ready(s.as_raw_fd(), libc::POLLHUP, Duration::ZERO)
}

#[cfg(test)]
mod tests;
