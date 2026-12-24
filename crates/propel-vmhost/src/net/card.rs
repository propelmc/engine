//! The guest's network card: the device, and its [`Link`] to the stack.

use super::WAITING;
use super::frame::{ETHERNET, MTU};
use crate::device::{Device, Virtio};
use crate::lock;
use crate::mem::{Bad, GuestMem};
use crate::queue::Queue;
use crate::wire::Backend;
use propel_proto::guest::GUEST_MAC_BYTES;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};

/// `virtio_net_hdr_v1`.
pub(super) const HEADER: usize = 12;
/// Feature bits: either side may leave a TCP or UDP checksum out (nothing between them can break a
/// packet), the MTU, the MAC, and a frame over several buffers.
pub(super) const FEATURES: u64 = 1 | 1 << 1 | 1 << 3 | 1 << 5 | 1 << 15;

/// What the stack is asked for from outside, besides frames.
#[derive(Debug)]
pub(super) enum Order {
    /// The guest reaches these backends and no others; to be told once that is so.
    Reach(Vec<Backend>, Sender<()>),
    /// A proxy of this guest, for its game port.
    Join(UnixStream),
}

/// Between the card and the stack.
#[derive(Debug)]
pub struct Link {
    /// Frames the stack hasn't taken yet.
    pub(super) sent: Mutex<Vec<Vec<u8>>>,
    pub(super) orders: Mutex<Vec<Order>>,
    /// Wakes the stack's `poll`: at most one byte is ever in it.
    pub(super) bell: UnixStream,
    pub(super) rung: AtomicBool,
    /// The stack waits for the guest to take frames. Only looked at and changed with the card locked.
    pub(super) full: AtomicBool,
    /// The next client's port (its place in the stack's `CLIENT_PORTS`). A snapshot keeps it: its guest
    /// still remembers the connections it had, and would drop a new one that looks like one of them.
    pub next_port: AtomicU16,
}

impl Link {
    /// The link, and the end of the bell that the stack listens to.
    fn new(next_port: u16) -> io::Result<(Arc<Link>, UnixStream)> {
        let (bell, ear) = UnixStream::pair()?;
        bell.set_nonblocking(true)?;
        ear.set_nonblocking(true)?;
        let l = Link {
            sent: Mutex::default(),
            orders: Mutex::default(),
            bell,
            rung: AtomicBool::new(false),
            full: AtomicBool::new(false),
            next_port: AtomicU16::new(next_port),
        };
        Ok((Arc::new(l), ear))
    }

    fn ring(&self) {
        if !self.rung.swap(true, Ordering::SeqCst) {
            let _ = (&self.bell).write(&[1]);
        }
    }

    fn order(&self, o: Order) {
        lock(&self.orders).push(o);
        self.ring();
    }

    /// Lets the guest reach `backends` and no others. On return that is so, and its connections to those
    /// that aren't there any more are over.
    pub fn reach(&self, backends: Vec<Backend>) {
        let (tell, done) = channel();
        self.order(Order::Reach(backends, tell));
        let _ = done.recv();
    }

    /// Joins `c`, which another VM's program opened, with the guest's game port.
    pub fn join(&self, c: UnixStream) {
        self.order(Order::Join(c));
    }
}

/// The guest's network card.
#[derive(Debug)]
pub struct Card {
    pub(super) link: Arc<Link>,
    pub(super) waiting: VecDeque<Vec<u8>>,
    /// For the stack, until it starts.
    pub(super) ear: Option<UnixStream>,
}

impl Card {
    /// A card for a guest whose next client comes from port `next_port` ([`Link::next_port`]).
    pub fn new(next_port: u16) -> io::Result<Card> {
        let (link, ear) = Link::new(next_port)?;
        Ok(Card {
            link,
            waiting: VecDeque::new(),
            ear: Some(ear),
        })
    }

    pub fn link(&self) -> Arc<Link> {
        self.link.clone()
    }

    /// Puts waiting frames into the guest's buffers, each over as many as it takes.
    pub(super) fn deliver(&mut self, q: &mut Queue, mem: &GuestMem) -> Result<bool, Bad> {
        let mut any = false;
        while let Some(f) = self.waiting.front() {
            let need = HEADER + f.len();
            let (mut room, mut chains) = (0, Vec::new());
            while room < need
                && let Some(c) = q.pop(mem)?
            {
                room += c.room();
                chains.push(c);
                if room < need && chains.len() >= usize::from(q.num) {
                    return Err(Bad(format!("a whole queue of buffers with {room} bytes")));
                }
            }
            if room < need {
                q.unpop(chains.len() as u16);
                break;
            }
            let mut b = vec![0; HEADER];
            b[0] = 2; // its checksums are fine (VIRTIO_NET_HDR_F_DATA_VALID)
            b[10..].copy_from_slice(&(chains.len() as u16).to_le_bytes());
            b.extend(f);
            let mut rest = &b[..];
            let mut done = Vec::with_capacity(chains.len());
            for c in &chains {
                let n = c.write(mem, rest)?;
                rest = &rest[n..];
                done.push((c.head, n as u32));
            }
            q.push(mem, &done)?;
            self.waiting.pop_front();
            any = true;
        }
        if self.waiting.len() < WAITING / 2 {
            self.room_again();
        }
        Ok(any && q.wants_interrupt(mem)?)
    }

    fn room_again(&self) {
        if self.link.full.swap(false, Ordering::SeqCst) {
            self.link.ring();
        }
    }

    /// Takes the guest's frames.
    fn collect(&mut self, q: &mut Queue, mem: &GuestMem) -> Result<bool, Bad> {
        let mut any = false;
        let interrupt = q.serve(mem, |c| {
            let mut f = c.read(mem, HEADER + ETHERNET + MTU)?;
            any = true;
            let mut sent = lock(&self.link.sent);
            if f.len() > HEADER && sent.len() < WAITING {
                f.drain(..HEADER);
                sent.push(f);
            }
            Ok(0)
        })?;
        if any {
            self.link.ring();
        }
        Ok(interrupt)
    }
}

impl Device for Card {
    const ID: u32 = 1;
    const QUEUES: usize = 2;

    fn features(&self) -> u64 {
        FEATURES
    }

    fn config(&self) -> Vec<u8> {
        let mut c = GUEST_MAC_BYTES.to_vec();
        c.extend([0; 4]); // its status and pairs of queues, both without their feature
        c.extend((MTU as u16).to_le_bytes());
        c
    }

    fn notify(&mut self, i: usize, queues: &mut [Queue], mem: &GuestMem) -> Result<bool, Bad> {
        match i {
            0 => self.deliver(&mut queues[0], mem),
            _ => self.collect(&mut queues[1], mem),
        }
    }

    /// Frames for a driver that is gone are lost.
    fn reset(&mut self) {
        self.waiting.clear();
        self.room_again();
    }
}

/// The card, shared with the stack's thread.
pub type Shared = Arc<Mutex<Virtio<Card>>>;
