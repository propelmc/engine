//! virtio over MMIO (virtio 1.2, version 2 registers): what every device of the VM has in common.
//!
//! A [`Device`] says what it is and answers its queues; [`Virtio`] is the register page its driver
//! talks to, and its interrupt line. The driver is the guest's: once it breaks the rules
//! ([`Bad`]) the device says so (`DEVICE_NEEDS_RESET`), does nothing more until it is reset, and the
//! rest of the VM goes on.
//!
//! The CPUs reach a device through [`Mmio`], the host's own threads (a client's connection, the
//! network) through [`Virtio::with`]; its mutex keeps them apart, and holding it keeps a snapshot
//! from being taken in the middle of either.

use crate::lock;
use crate::mem::{Bad, GuestMem};
use crate::queue::Queue;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, MutexGuard};

const MAGIC: u32 = u32::from_le_bytes(*b"virt");
const VENDOR: u32 = u32::from_le_bytes(*b"prpl");
/// `VIRTIO_F_VERSION_1`: every device offers it.
const VERSION_1: u64 = 1 << 32;
/// `DEVICE_NEEDS_RESET`.
const NEEDS_RESET: u32 = 0x40;
/// Why there is an interrupt: a queue has answers; the device's state changed.
const USED: u32 = 1;
const CHANGED: u32 = 2;
/// Where a device's own configuration starts.
const CONFIG: u64 = 0x100;

/// The interrupt controller's input lines.
pub trait Irq: Send + Sync + std::fmt::Debug {
    fn set(&self, line: u32, high: bool);
}

/// What makes one kind of device.
pub trait Device: Send + std::fmt::Debug {
    /// Its virtio device type.
    const ID: u32;
    const QUEUES: usize;
    /// The feature bits it offers besides `VERSION_1`.
    fn features(&self) -> u64 {
        0
    }
    /// Its configuration space.
    fn config(&self) -> Vec<u8> {
        Vec::new()
    }
    /// The driver put something into queue `q`. True: it gets an interrupt.
    fn notify(&mut self, q: usize, queues: &mut [Queue], mem: &GuestMem) -> Result<bool, Bad>;
    /// Its driver starts again, or broke the rules: nothing of what was between them counts any more.
    fn reset(&mut self) {}
    /// The VM starts from a snapshot: whether the driver has something to hear about it.
    fn restored(&mut self, _queues: &mut [Queue], _mem: &GuestMem) -> Result<bool, Bad> {
        Ok(false)
    }
}

/// A device's registers, all that a snapshot keeps of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Regs {
    pub device_features_sel: u32,
    pub driver_features_sel: u32,
    pub driver_features: u64,
    pub queue_sel: u32,
    pub queues: Vec<Queue>,
    pub status: u32,
    pub interrupt: u32,
}

/// A device on its register page.
#[derive(Debug)]
pub struct Virtio<D> {
    pub dev: D,
    regs: Regs,
    mem: Arc<GuestMem>,
    irq: Arc<dyn Irq>,
    line: u32,
}

impl<D: Device> Virtio<D> {
    pub fn new(dev: D, mem: Arc<GuestMem>, irq: Arc<dyn Irq>, line: u32) -> Virtio<D> {
        Virtio {
            dev,
            regs: Regs {
                queues: vec![Queue::default(); D::QUEUES],
                ..Regs::default()
            },
            mem,
            irq,
            line,
        }
    }

    /// Whether its driver broke the rules, so that it does nothing until it is reset.
    pub fn stopped(&self) -> bool {
        self.regs.status & NEEDS_RESET != 0
    }

    /// Works on the device with its queues: true from `f` interrupts the guest, and an error stops
    /// the device. Nothing happens while it is stopped.
    pub fn with(&mut self, f: impl FnOnce(&mut D, &mut [Queue], &GuestMem) -> Result<bool, Bad>) {
        if self.stopped() {
            return;
        }
        match f(&mut self.dev, &mut self.regs.queues, &self.mem) {
            Ok(false) => {}
            Ok(true) => self.raise(USED),
            Err(e) => {
                crate::log_few(&format!("device {} stopped until it is reset: {e}", D::ID));
                self.regs.status |= NEEDS_RESET;
                self.dev.reset();
                self.raise(CHANGED);
            }
        }
    }

    fn raise(&mut self, why: u32) {
        self.regs.interrupt |= why;
        self.irq.set(self.line, true);
    }

    fn acknowledge(&mut self, what: u32) {
        self.regs.interrupt &= !what;
        if self.regs.interrupt == 0 {
            self.irq.set(self.line, false);
        }
    }

    fn register(&self, off: u64) -> u32 {
        match off {
            0x00 => MAGIC,
            0x04 => 2,
            0x08 => D::ID,
            0x0c => VENDOR,
            0x10 => {
                let all = self.dev.features() | VERSION_1;
                match self.regs.device_features_sel {
                    0 => all as u32,
                    1 => (all >> 32) as u32,
                    _ => 0,
                }
            }
            0x34 if (self.regs.queue_sel as usize) < D::QUEUES => u32::from(crate::queue::MAX),
            0x44 => self
                .regs
                .queues
                .get(self.regs.queue_sel as usize)
                .is_some_and(|q| q.ready)
                .into(),
            0x60 => self.regs.interrupt,
            0x70 => self.regs.status,
            // No shared memory region: its length reads as all ones.
            0xb0 | 0xb4 => u32::MAX,
            _ => 0,
        }
    }

    fn set_register(&mut self, off: u64, v: u32) {
        let low = |a: &mut u64| *a = *a & !0xffff_ffff | u64::from(v);
        let high = |a: &mut u64| *a = *a & 0xffff_ffff | u64::from(v) << 32;
        match off {
            0x14 => self.regs.device_features_sel = v,
            0x24 => self.regs.driver_features_sel = v,
            0x20 => match self.regs.driver_features_sel {
                0 => low(&mut self.regs.driver_features),
                1 => high(&mut self.regs.driver_features),
                _ => {}
            },
            0x30 => self.regs.queue_sel = v,
            0x50 if (v as usize) < D::QUEUES => self.with(|d, q, m| d.notify(v as usize, q, m)),
            0x64 => self.acknowledge(v),
            0x70 if v == 0 => {
                self.regs = Regs {
                    queues: vec![Queue::default(); D::QUEUES],
                    ..Regs::default()
                };
                self.irq.set(self.line, false);
                self.dev.reset();
            }
            0x70 => self.regs.status = self.regs.status & NEEDS_RESET | v,
            _ => {
                let Some(q) = self.regs.queues.get_mut(self.regs.queue_sel as usize) else {
                    return;
                };
                match off {
                    0x38 => q.num = u16::try_from(v).unwrap_or(0),
                    0x44 => q.ready = v & 1 != 0,
                    0x80 => low(&mut q.desc),
                    0x84 => high(&mut q.desc),
                    0x90 => low(&mut q.avail),
                    0x94 => high(&mut q.avail),
                    0xa0 => low(&mut q.used),
                    0xa4 => high(&mut q.used),
                    _ => {}
                }
            }
        }
    }
}

/// A device's register page as the CPUs see it, whatever the device.
pub trait Mmio: Send + Sync + std::fmt::Debug {
    /// A read of `len` bytes at `off`.
    fn read(&self, off: u64, len: usize) -> u64;
    fn write(&self, off: u64, v: u64);
    /// Keeps every thread off the device, for as long as the answer lives; its registers.
    fn hold(&self) -> Box<dyn Held + '_>;
    /// Puts back what a snapshot kept, and tells the driver what it must know.
    fn restore(&self, regs: Regs) -> Result<(), String>;
}

/// A device nobody works on ([`Mmio::hold`]).
pub trait Held {
    fn regs(&self) -> Regs;
}

impl<D: Device> Held for MutexGuard<'_, Virtio<D>> {
    fn regs(&self) -> Regs {
        self.regs.clone()
    }
}

impl<D: Device> Mmio for Mutex<Virtio<D>> {
    fn read(&self, off: u64, len: usize) -> u64 {
        let d = lock(self);
        let Some(from) = off.checked_sub(CONFIG) else {
            return d.register(off).into();
        };
        let config = d.dev.config();
        let mut b = [0; 8];
        for (to, i) in b.iter_mut().zip(from..).take(len) {
            *to = config.get(i as usize).copied().unwrap_or(0);
        }
        u64::from_le_bytes(b)
    }

    fn write(&self, off: u64, v: u64) {
        lock(self).set_register(off, v as u32);
    }

    fn hold(&self) -> Box<dyn Held + '_> {
        Box::new(lock(self))
    }

    fn restore(&self, regs: Regs) -> Result<(), String> {
        let mut d = lock(self);
        if regs.queues.len() != D::QUEUES {
            return Err(format!(
                "device {} had {} queues, it has {} now",
                D::ID,
                regs.queues.len(),
                D::QUEUES
            ));
        }
        d.regs = regs;
        if d.regs.interrupt != 0 {
            d.irq.set(d.line, true);
        }
        d.with(D::restored);
        Ok(())
    }
}

#[cfg(test)]
pub mod testkit {
    use super::*;

    /// Interrupt lines that only remember their level.
    #[derive(Debug, Default)]
    pub struct Lines(pub Mutex<std::collections::BTreeMap<u32, bool>>);

    impl Irq for Lines {
        fn set(&self, line: u32, high: bool) {
            lock(&self.0).insert(line, high);
        }
    }

    impl Lines {
        pub fn high(&self, line: u32) -> bool {
            lock(&self.0).get(&line).copied().unwrap_or(false)
        }
    }

    impl<D: Device> Virtio<D> {
        /// Sets queue `i` up as `q` says, the way a driver does.
        pub fn set_queue(&mut self, i: usize, q: &Queue) {
            self.regs.queues[i] = q.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::Lines;
    use super::*;
    use crate::queue::testkit::{Driver, START, buf, mem};

    /// Answers every request with one byte; a request of one byte breaks it.
    #[derive(Debug)]
    struct Echo {
        restored: bool,
    }

    impl Device for Echo {
        const ID: u32 = 42;
        const QUEUES: usize = 2;
        fn features(&self) -> u64 {
            0b101
        }
        fn config(&self) -> Vec<u8> {
            vec![1, 2, 3, 4, 5]
        }
        fn notify(&mut self, q: usize, queues: &mut [Queue], mem: &GuestMem) -> Result<bool, Bad> {
            let mut any = false;
            while let Some(c) = queues[q].pop(mem)? {
                if c.room() == 1 {
                    return Err(Bad("one byte".into()));
                }
                queues[q].push(mem, &[(c.head, c.write(mem, b"!")? as u32)])?;
                any = true;
            }
            Ok(any && queues[q].wants_interrupt(mem)?)
        }
        fn restored(&mut self, _: &mut [Queue], _: &GuestMem) -> Result<bool, Bad> {
            self.restored = true;
            Ok(true)
        }
    }

    fn echo() -> (Mutex<Virtio<Echo>>, Arc<GuestMem>, Arc<Lines>) {
        let (m, l) = (Arc::new(mem()), Arc::new(Lines::default()));
        let d = Virtio::new(Echo { restored: false }, m.clone(), l.clone(), 33);
        (Mutex::new(d), m, l)
    }

    /// Sets up queue `i` through the registers, as Linux does.
    fn set_up(d: &dyn Mmio, i: u64, q: &Queue) {
        d.write(0x30, i);
        assert_eq!(d.read(0x34, 4), 256);
        assert_eq!(d.read(0x44, 4), 0);
        d.write(0x38, q.num.into());
        for (at, v) in [(0x80, q.desc), (0x90, q.avail), (0xa0, q.used)] {
            d.write(at, v & 0xffff_ffff);
            d.write(at + 4, v >> 32);
        }
        d.write(0x44, 1);
        assert_eq!(d.read(0x44, 4), 1);
    }

    #[test]
    fn a_driver_finds_the_device_and_uses_it() {
        let (d, m, l) = echo();
        let d: &dyn Mmio = &d;
        assert_eq!(d.read(0, 4), 0x7472_6976);
        assert_eq!((d.read(4, 4), d.read(8, 4)), (2, 42));
        assert_eq!(d.read(0x0c, 4), u64::from(u32::from_le_bytes(*b"prpl")));
        assert_eq!(d.read(0x10, 4), 0b101);
        d.write(0x14, 1);
        assert_eq!(d.read(0x10, 4), 1); // VERSION_1
        d.write(0x14, 2);
        assert_eq!(d.read(0x10, 4), 0);
        for (sel, v) in [(0, 0b1), (1, 1), (2, 9)] {
            d.write(0x24, sel);
            d.write(0x20, v);
        }
        d.write(0x70, 11);
        assert_eq!(d.read(0x70, 4), 11);
        assert_eq!(d.read(0xb0, 4), u64::from(u32::MAX));
        assert_eq!(d.read(0xfc, 4), 0);
        // Its configuration, a byte or more at a time, and nothing past its end.
        assert_eq!((d.read(0x100, 1), d.read(0x101, 2)), (1, 0x0302));
        assert_eq!(d.read(0x104, 4), 5);
        assert_eq!(d.read(0x100, 8), 0x05_0403_0201);
        let mut q = Driver::new(START, 8);
        set_up(d, 1, &q.q);
        let h = q.offer(&m, &[buf(START + 0x8000, 4, true)]);
        assert!(!l.high(33));
        d.write(0x50, 1);
        assert_eq!(q.answers(&m), [(h, 1)]);
        assert!(l.high(33));
        assert_eq!(d.read(0x60, 4), 1);
        d.write(0x64, 1);
        assert!(!l.high(33));
        let r = d.hold().regs();
        assert_eq!(
            (r.driver_features, r.status, r.queues[1].next),
            (1 << 32 | 1, 11, 1)
        );
        // Queues it doesn't have.
        d.write(0x50, 2);
        d.write(0x30, 2);
        assert_eq!((d.read(0x34, 4), d.read(0x44, 4)), (0, 0));
        d.write(0x44, 1);
        d.write(0x70, 0);
        let clean = Regs {
            queues: vec![Queue::default(); 2],
            ..Regs::default()
        };
        assert_eq!(d.hold().regs(), clean);
    }

    #[test]
    fn a_driver_that_breaks_the_rules_stops_only_its_device() {
        let (d, m, l) = echo();
        let mut q = Driver::new(START, 8);
        set_up(&d, 0, &q.q);
        d.write(0x70, 15);
        q.offer(&m, &[buf(START + 0x8000, 1, true)]);
        d.write(0x50, 0);
        assert!(lock(&d).stopped());
        assert_eq!(d.read(0x70, 4), 15 | 0x40);
        assert_eq!(d.read(0x60, 4), 2);
        assert!(l.high(33));
        // It stays stopped, whatever the driver writes, until it is reset.
        d.write(0x70, 15);
        assert_eq!(d.read(0x70, 4), 15 | 0x40);
        q.offer(&m, &[buf(START + 0x8000, 4, true)]);
        d.write(0x50, 0);
        assert_eq!(q.answers(&m), []);
        // However often that is, the log doesn't grow with it.
        for _ in 0..100 {
            d.write(0x70, 0);
            assert!(!l.high(33));
            assert_eq!(d.read(0x70, 4), 0);
            let mut q = Driver::new(START, 8);
            set_up(&d, 0, &q.q);
            q.offer(&m, &[buf(START + 0x8000, 1, true)]);
            d.write(0x50, 0);
            assert!(lock(&d).stopped());
        }
        d.write(0x70, 0);
        // A queue larger than any is none.
        d.write(0x30, 0);
        d.write(0x38, 1 << 16);
        assert_eq!(d.hold().regs().queues[0].num, 0);
    }

    #[test]
    fn a_snapshot_keeps_the_registers() {
        let (d, m, _) = echo();
        let mut q = Driver::new(START, 8);
        set_up(&d, 0, &q.q);
        q.offer(&m, &[buf(START + 0x8000, 4, true)]);
        d.write(0x50, 0);
        let regs = d.hold().regs();
        let kept: Regs = serde_json::from_slice(&serde_json::to_vec(&regs).unwrap()).unwrap();
        assert_eq!(kept, regs);
        let (e, _, l) = echo();
        e.restore(kept).unwrap();
        assert!(l.high(33), "an interrupt nobody had taken yet comes again");
        assert!(lock(&e).dev.restored);
        assert_eq!(e.hold().regs(), regs);
        let e = e.restore(Regs::default()).unwrap_err();
        assert_eq!(e, "device 42 had 0 queues, it has 2 now");
    }
}
