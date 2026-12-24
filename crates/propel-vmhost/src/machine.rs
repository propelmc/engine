//! The machine: its memory, its CPUs' threads and its devices, put together, started, paused and written
//! to a snapshot.
//!
//! One VM per process (Apple's framework allows no more), one thread per CPU. The interrupt
//! controller (a GICv3) and the timers are the framework's; everything else a guest finds is in the
//! device modules, where [`board`] says.
//!
//! **CPUs are created one after the other.** The framework gives the first one the interrupt
//! controller's first part (its redistributor), and so on, whatever number they say they have; a
//! snapshot's interrupts would reach the wrong CPU of a clone in another order.
//!
//! **Paused is final.** [`Machine::pause`] stops every CPU between two instructions, and never while
//! one is handling an interrupt: the framework doesn't keep which interrupt is active, so a clone
//! that ends it would take its whole VM down. Until all of them are free of one it lets them go on
//! and tries again. From then on nothing runs again in this process. If it can't, the guest goes on.
//!
//! A CPU stands still ([`Power::Still`]) until its own thread says that it runs again, and nobody asks
//! for the next stop before all of them did: so a stop never meets a CPU that still waits in the last
//! one.
//!
//! **A snapshot's memory** is mapped privately, so that clones share what they don't write to. Pages
//! that the guest reports as free are replaced by fresh zeroes ([`Pages::free`]).

use crate::balloon::Balloon;
use crate::blk::Blk;
use crate::board::{self, GICD, GICR, MOST_CPUS, MOST_MEMORY_MIB, RAM, RTC, SERIAL, SLOT, VIRTIO};
use crate::class::Raised;
use crate::cpu::{self, Regs};
use crate::device::{Irq, Mmio, Virtio};
use crate::hv::{self, Hv, Object, Vcpu, check};
use crate::mem::{Bad, GuestMem};
use crate::net::{self, Card};
use crate::pages::{Failed, PAGE, Pages};
use crate::rng::Rng;
use crate::serial::{Log, Serial};
use crate::state::{self, Cpu, FORMAT, State};
use crate::vsock::Vsock;
use crate::{lock, wait_while};
use std::fs::File;
use std::io::Write;
use std::os::unix::thread::JoinHandleExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Shared interrupts are numbered from here on.
const SHARED: u32 = 32;
/// How long [`Machine::pause`] waits for the CPUs, and a moment without an interrupt.
const PAUSE: Duration = Duration::from_secs(5);

/// The interrupt controller's shared lines.
#[derive(Clone, Copy)]
struct Gic(&'static Hv);

impl std::fmt::Debug for Gic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gic")
    }
}

impl Irq for Gic {
    fn set(&self, line: u32, high: bool) {
        // SAFETY: the controller exists as long as the process does.
        let r = unsafe { (self.0.hv_gic_set_spi)(SHARED + line, high) };
        if let Err(e) = check(r, "set an interrupt") {
            crate::log_few(&e);
        }
    }
}

/// What a CPU does.
#[derive(Debug, Default)]
enum Power {
    /// The guest hasn't started it.
    #[default]
    Off,
    /// Its thread is to give it this and run it.
    Starting(Cpu),
    Running,
    /// Paused, and this is what it holds.
    Still(Cpu),
}

/// The CPUs' threads and whoever starts, pauses or waits for them.
#[derive(Debug, Default)]
struct Cpus {
    /// The framework's name of each, and what it does.
    all: Vec<(Vcpu, Power)>,
    /// Every CPU's counter is this far behind the host's.
    offset: Option<u64>,
    /// Why one couldn't start.
    failed: Option<String>,
    /// Their threads, which run as long as the process.
    threads: Vec<libc::pthread_t>,
    /// [`Machine::pause`] worked: nothing runs any more.
    paused: bool,
}

impl Cpus {
    fn any_starting(&self) -> bool {
        self.all.iter().any(|c| matches!(c.1, Power::Starting(_)))
    }

    /// Those that the guest started and that don't stand still (yet).
    fn moving(&self) -> Vec<Vcpu> {
        let moves = |c: &&(Vcpu, Power)| matches!(c.1, Power::Starting(_) | Power::Running);
        self.all.iter().filter(moves).map(|c| c.0).collect()
    }

    /// What each holds, if it stands still.
    fn held(&self) -> impl Iterator<Item = Option<&Cpu>> {
        self.all.iter().map(|c| match &c.1 {
            Power::Still(c) => Some(c),
            _ => None,
        })
    }

    /// Whether one that stands still was in the middle of an interrupt.
    fn any_in_interrupt(&self) -> bool {
        let mut interrupts = self.held().flatten().flat_map(|c| &c.interrupts);
        interrupts.any(|(r, v)| hv::ACTIVE.contains(r) && *v != 0)
    }
}

/// A VM.
pub struct Machine {
    hv: &'static Hv,
    mem: Arc<GuestMem>,
    disks: Vec<bool>,
    devices: Vec<Arc<dyn Mmio>>,
    pub vsock: crate::vsock::Shared,
    pub card: net::Shared,
    pub link: Arc<net::Link>,
    pages: Arc<Pages>,
    serial: Mutex<Serial>,
    cpus: Mutex<Cpus>,
    changed: Condvar,
    /// The CPUs are to stand still: each looks before it enters the guest.
    pause: AtomicBool,
    end: Sender<End>,
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Machine")
            .field("mem", &self.mem)
            .field("devices", &self.devices)
            .finish_non_exhaustive()
    }
}

/// Why a VM is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The guest powered off or restarted, which is the same here.
    Off,
    /// Nobody wants it any more.
    Unwanted,
    Failed(String),
}

/// The parts a machine is put together from.
#[derive(Debug)]
pub struct Parts {
    /// Images and whether each is read-only.
    pub disks: Vec<(File, bool)>,
    pub console: Log,
    pub end: Sender<End>,
    /// [`crate::wire::Spec::behind`].
    pub behind: bool,
}

/// How many bytes one CPU's part of the interrupt controller takes.
fn redistributor(hv: &Hv) -> Result<u64, String> {
    let mut n = 0;
    // SAFETY: a live place for the answer.
    check(
        unsafe { (hv.hv_gic_get_redistributor_size)(&raw mut n) },
        "size of a redistributor",
    )?;
    Ok(n as u64)
}

/// The host's clock, which the guest's counters follow.
fn now() -> u64 {
    // SAFETY: no preconditions.
    unsafe { hv::mach_absolute_time() }
}

impl Machine {
    /// Starts the kernel `img` on `cpus` CPUs with `mem_mib` of memory.
    pub fn boot(
        img: &[u8],
        cmdline: &str,
        cpus: usize,
        mem_mib: u64,
        parts: Parts,
    ) -> Result<Arc<Machine>, String> {
        if mem_mib == 0 || mem_mib > MOST_MEMORY_MIB {
            return Err(format!("a VM has up to {MOST_MEMORY_MIB} MiB of memory"));
        }
        let memory = mem_mib << 20;
        let (offset, size) = board::kernel(img, memory).map_err(|e| format!("the kernel: {e}"))?;
        let mem = GuestMem::map(RAM, memory, None).map_err(|e| format!("map the memory: {e}"))?;
        let m = Machine::new(mem, None, cpus, 0, parts)?;
        let bad = |e: Bad| format!("load the kernel: {e}");
        m.mem.put(RAM + offset, img).map_err(bad)?;
        let redistributors = redistributor(m.hv)? * cpus as u64;
        let tree = board::tree(cmdline, memory, cpus, m.devices.len(), redistributors);
        let at = (RAM + offset + size).next_multiple_of(2 << 20);
        m.mem.put(at, &tree).map_err(bad)?;
        m.go(vec![Some(cpu::first(RAM + offset, at))])?;
        Ok(m)
    }

    /// Goes on where the snapshot `vmstate` with the memory in `mem` was taken.
    pub fn restore(vmstate: &[u8], mem: File, parts: Parts) -> Result<Arc<Machine>, String> {
        let (st, controller) = State::decode(vmstate).map_err(|e| format!("the snapshot: {e}"))?;
        let disks: Vec<bool> = parts.disks.iter().map(|d| d.1).collect();
        if disks != st.disks {
            return Err(format!(
                "the snapshot has disks {:?} (read-only?), it is given {disks:?}",
                st.disks
            ));
        }
        let map = GuestMem::map(RAM, st.memory, Some(&mem)).map_err(|e| format!("the snapshot: {e}"))?;
        let m = Machine::new(map, Some(mem), st.cpus.len(), st.next_port, parts)?;
        // SAFETY: a live buffer of the length passed.
        check(
            unsafe { (m.hv.hv_gic_set_state)(controller.as_ptr().cast(), controller.len()) },
            "restore the interrupt controller",
        )?;
        if st.devices.len() != m.devices.len() {
            return Err(format!(
                "the snapshot has {} devices, not {}",
                st.devices.len(),
                m.devices.len()
            ));
        }
        for (d, r) in m.devices.iter().zip(st.devices) {
            d.restore(r)?;
        }
        lock(&m.serial).restore(st.serial);
        // They stopped one after the other: from the last one on, no CPU sees a time again.
        let last = st.cpus.iter().flatten().map(|c| c.counter).max();
        lock(&m.cpus).offset = last.map(|last| now().wrapping_sub(last));
        m.go(st.cpus)?;
        Ok(m)
    }

    /// The machine with its CPUs off.
    fn new(
        mem: GuestMem,
        snapshot: Option<File>,
        cpus: usize,
        next_port: u16,
        parts: Parts,
    ) -> Result<Arc<Machine>, String> {
        let hv = hv::get()?;
        if cpus == 0 || cpus > MOST_CPUS {
            return Err(format!("a VM has 1 to {MOST_CPUS} CPUs, not {cpus}"));
        }
        // SAFETY: the memory stays mapped as long as the VM, which is as long as the process.
        unsafe {
            check((hv.hv_vm_create)(std::ptr::null_mut()), "create the VM")?;
            let p = mem.at(RAM, mem.len()).map_err(|e| e.to_string())?;
            check(
                (hv.hv_vm_map)(p.cast(), RAM, mem.len() as usize, hv::ALL),
                "give it its memory",
            )?;
            let g = (hv.hv_gic_config_create)();
            check((hv.hv_gic_config_set_distributor_base)(g, GICD), "place the GIC")?;
            check(
                (hv.hv_gic_config_set_redistributor_base)(g, GICR),
                "place the GIC",
            )?;
            check((hv.hv_gic_create)(g), "create the interrupt controller")?;
            hv::os_release(g);
        }
        let mem = Arc::new(mem);
        let irq: Arc<dyn Irq> = Arc::new(Gic(hv));
        let disks = parts.disks.iter().map(|d| d.1).collect();
        let mut devices = Vec::<Arc<dyn Mmio>>::new();
        for (f, read_only) in parts.disks {
            let d = Blk::new(f, read_only).map_err(|e| format!("a disk: {e}"))?;
            devices.push(shared(d, &mem, &irq, board::line(devices.len())));
        }
        let card = Card::new(next_port).map_err(|e| format!("the network: {e}"))?;
        let link = card.link();
        let card = shared(card, &mem, &irq, board::line(devices.len()));
        devices.push(card.clone());
        let vsock = Vsock::new().map_err(|e| format!("the vsock: {e}"))?;
        let vsock = shared(vsock, &mem, &irq, board::line(devices.len()));
        devices.push(vsock.clone());
        devices.push(shared(Rng, &mem, &irq, board::line(devices.len())));
        let pages = Arc::new(Pages::new(snapshot));
        let (p, end, behind) = (pages.clone(), parts.end.clone(), parts.behind);
        let take_back = move |m: &GuestMem, at, len| match p.free(hv, m, at, len) {
            Ok(()) => Ok(()),
            Err(Failed::Kept(e)) => Err(e),
            Err(Failed::Lost(e)) => {
                let _ = end.send(End::Failed(e.clone()));
                Err(Bad(e))
            }
        };
        let balloon = Balloon(Box::new(take_back));
        devices.push(shared(balloon, &mem, &irq, board::line(devices.len())));
        let m = Arc::new(Machine {
            hv,
            mem,
            disks,
            devices,
            vsock,
            card,
            link,
            pages,
            serial: Mutex::new(Serial::new(Box::new(parts.console), irq, board::SERIAL_LINE)),
            cpus: Mutex::new(Cpus {
                all: (0..cpus).map(|_| Default::default()).collect(),
                ..Cpus::default()
            }),
            changed: Condvar::new(),
            pause: AtomicBool::new(false),
            end: parts.end,
        });
        // In their order (see the module's docs), and all of them before anything touches the interrupt
        // controller's state.
        for i in 0..cpus {
            let (made, wait) = std::sync::mpsc::channel();
            let (m, all) = (m.clone(), &m.cpus);
            let thread = std::thread::Builder::new()
                .name(format!("cpu{i}"))
                .stack_size(256 << 10)
                .spawn(move || match cpu::create(m.hv, i, behind) {
                    Ok((r, exit)) => {
                        lock(&m.cpus).all[i].0 = r.cpu;
                        let _ = made.send(Ok(()));
                        // Without one of its CPUs the VM has no use for the rest of itself.
                        if let Err(e) = m.cpu(i, r, exit) {
                            let _ = m.end.send(End::Failed(e));
                        }
                    }
                    Err(e) => drop(made.send(Err(e))),
                })
                .map_err(|e| format!("start a CPU's thread: {e}"))?;
            lock(all).threads.push(thread.as_pthread_t());
            wait.recv().map_err(|_| "a CPU didn't start")??;
        }
        Ok(m)
    }

    /// Starts the CPUs that have something to start with, and returns once they run.
    fn go(&self, first: Vec<Option<Cpu>>) -> Result<(), String> {
        let mut c = lock(&self.cpus);
        for ((_, power), first) in c.all.iter_mut().zip(first) {
            *power = first.map_or(Power::Off, Power::Starting);
        }
        self.changed.notify_all();
        let on = |c: &mut Cpus| c.any_starting() && c.failed.is_none();
        let mut c = wait_while(&self.changed, c, Duration::MAX, on);
        c.failed.take().map_or(Ok(()), Err)
    }

    /// Has the CPUs give way to nothing any more ([`Parts::behind`]).
    pub fn hurry(&self) {
        for t in &lock(&self.cpus).threads {
            // For good.
            std::mem::forget(Raised::of(*t));
        }
    }

    /// Stops the guest for good (see the module's docs). If that fails it goes on.
    pub fn pause(&self) -> Result<(), String> {
        let end = Instant::now() + PAUSE;
        let mut tries = 0;
        loop {
            tries += 1;
            let stopped = self.stop(end);
            if stopped == Ok(true) {
                return Ok(());
            }
            self.go_on();
            stopped?;
            if Instant::now() > end {
                return Err(format!(
                    "a CPU was in the middle of an interrupt {tries} times in a row"
                ));
            }
            // At odd intervals, so as not to meet the guest's own timer every time.
            std::thread::sleep(Duration::from_micros(50 + 37 * (tries % 8)));
        }
    }

    /// Makes every CPU stand still, which has to work by `end`. True: it can stay so, as none of them is
    /// in the middle of an interrupt.
    fn stop(&self, end: Instant) -> Result<bool, String> {
        self.pause.store(true, Ordering::SeqCst);
        let mut c = lock(&self.cpus);
        loop {
            let moving = c.moving();
            if moving.is_empty() {
                c.paused = !c.any_in_interrupt();
                return Ok(c.paused);
            }
            if Instant::now() > end {
                return Err(format!("a CPU didn't stop within {PAUSE:?}"));
            }
            // SAFETY: CPUs of this VM, as many as are told.
            check(
                unsafe { (self.hv.hv_vcpus_exit)(moving.as_ptr(), moving.len() as u32) },
                "stop the CPUs",
            )?;
            // One that was on its way into the guest doesn't notice: ask again.
            let on = |c: &mut Cpus| !c.moving().is_empty();
            c = wait_while(&self.changed, c, Duration::from_millis(2), on);
        }
    }

    /// Lets the CPUs go on, and returns once none stands still any more.
    fn go_on(&self) {
        self.pause.store(false, Ordering::SeqCst);
        let c = lock(&self.cpus);
        self.changed.notify_all();
        let on = |c: &mut Cpus| c.held().flatten().next().is_some();
        drop(wait_while(&self.changed, c, Duration::MAX, on));
    }

    /// Writes the paused VM to two files; how many bytes of memory weren't only zeroes. The memory's may
    /// be there already, empty, with its room taken ([`state::take_room`]).
    pub fn snapshot(&self, vmstate: &Path, mem: &Path) -> Result<u64, String> {
        let cpus = {
            let c = lock(&self.cpus);
            if !c.paused {
                return Err("only a paused VM can be written".into());
            }
            c.held().map(Option::<&Cpu>::cloned).collect()
        };
        // The host's own threads put things into the guest's memory too: not from here on.
        let held: Vec<_> = self.devices.iter().map(|d| d.hold()).collect();
        let controller = self.controller()?;
        let st = State {
            format: FORMAT,
            memory: self.mem.len(),
            disks: self.disks.clone(),
            cpus,
            devices: held.iter().map(|d| d.regs()).collect(),
            serial: lock(&self.serial).state,
            next_port: self.link.next_port.load(Ordering::SeqCst),
        };
        let blank = self.pages.blank(&self.mem).map_err(|e| e.to_string())?;
        write_file(File::options().create_new(true), vmstate, |mut f| {
            f.write_all(&st.encode(&controller)?)?;
            Ok(())
        })?;
        write_file(File::options().create(true).truncate(false), mem, |f| {
            state::save_memory(&self.mem, &f, PAGE, &blank)
        })
        .inspect_err(|_| {
            let _ = std::fs::remove_file(vmstate);
        })
    }

    /// The interrupt controller's state.
    fn controller(&self) -> Result<Vec<u8>, String> {
        /// Released when it goes.
        struct Owned(Object);
        impl Drop for Owned {
            fn drop(&mut self) {
                // SAFETY: an object this side owns.
                unsafe { hv::os_release(self.0) }
            }
        }
        // SAFETY: no CPU runs (its caller made sure), and the buffer has the size asked for.
        unsafe {
            let s = Owned((self.hv.hv_gic_state_create)());
            if s.0.is_null() {
                return Err("the interrupt controller has no state to save".into());
            }
            let mut n = 0;
            check(
                (self.hv.hv_gic_state_get_size)(s.0, &raw mut n),
                "size of the interrupt controller's state",
            )?;
            let mut b = vec![0; n];
            check(
                (self.hv.hv_gic_state_get_data)(s.0, b.as_mut_ptr().cast()),
                "save the interrupt controller",
            )?;
            Ok(b)
        }
    }
}

/// Fills the file `p`, opened as `how` says; one that can't be filled is removed. One with anything in it
/// is somebody's, a snapshot that runs maybe: it stays as it is.
fn write_file<T>(
    how: &mut std::fs::OpenOptions,
    p: &Path,
    f: impl FnOnce(File) -> std::io::Result<T>,
) -> Result<T, String> {
    let empty = how
        .write(true)
        .open(p)
        .and_then(|file| match file.metadata()?.len() {
            0 => Ok(file),
            _ => Err(std::io::Error::from_raw_os_error(libc::EEXIST)),
        });
    let filled = empty.and_then(|file| {
        f(file).inspect_err(|_| {
            let _ = std::fs::remove_file(p);
        })
    });
    filled.map_err(|e| format!("write {}: {e}", p.display()))
}

fn shared<D: crate::device::Device>(
    d: D,
    mem: &Arc<GuestMem>,
    irq: &Arc<dyn Irq>,
    line: u32,
) -> Arc<Mutex<Virtio<D>>> {
    Arc::new(Mutex::new(Virtio::new(d, mem.clone(), irq.clone(), line)))
}

// ---- a CPU's thread ---------------------------------------------------------------------------

/// Exception classes (`ESR_ELx.EC`) a guest comes back with.
const WFX: u64 = 0x01;
const HVC: u64 = 0x16;
const SMC: u64 = 0x17;
const SYSTEM_REGISTER: u64 = 0x18;
const SVE: u64 = 0x19;
const SME: u64 = 0x1d;
const INSTRUCTION_ABORT: u64 = 0x20;
const DATA_ABORT: u64 = 0x24;

/// Where a CPU found no memory last, and how often pages had been replaced by the time it was to be
/// there again.
type Fault = Option<(u64, u64)>;

impl Machine {
    /// Runs CPU `i`, the calling thread's, for as long as the VM lives.
    fn cpu(&self, i: usize, r: Regs, exit: *const hv::Exit) -> Result<(), String> {
        self.begin(i, r)?;
        let mut fault = None;
        loop {
            if self.pause.load(Ordering::SeqCst) {
                self.stand_still(i, r.save()?);
            }
            // SAFETY: this thread's CPU; `exit` is the framework's, valid as long as the CPU is, and
            // only written while it runs.
            let exit = unsafe {
                check((self.hv.hv_vcpu_run)(r.cpu), "run a CPU")?;
                &*exit
            };
            match exit.reason {
                hv::EXIT_CANCELED => {}
                hv::EXIT_EXCEPTION => {
                    self.handle(r, exit, &mut fault)
                        .map_err(|e| format!("CPU {i} at {:#x}: {e}", r.get(hv::PC).unwrap_or(0)))?;
                }
                o => return Err(format!("CPU {i} stopped for a reason nobody knows ({o})")),
            }
        }
    }

    /// Waits until CPU `i` is to start, and gives it what it starts with.
    fn begin(&self, i: usize, r: Regs) -> Result<(), String> {
        let off = |c: &mut Cpus| !matches!(c.all[i].1, Power::Starting(_));
        let mut c = wait_while(&self.changed, lock(&self.cpus), Duration::MAX, off);
        let offset = *c.offset.get_or_insert_with(now);
        let first = match &c.all[i].1 {
            Power::Starting(first) => first.clone(),
            other => return Err(format!("CPU {i} was to start and is {other:?}")),
        };
        drop(c);
        let loaded = r.load(&first, offset);
        let mut c = lock(&self.cpus);
        match &loaded {
            Ok(()) => c.all[i].1 = Power::Running,
            Err(e) => c.failed = Some(e.clone()),
        }
        self.changed.notify_all();
        loaded
    }

    /// Keeps CPU `i`, which holds `c`, from running until it is told to go on.
    fn stand_still(&self, i: usize, c: Cpu) {
        let mut g = lock(&self.cpus);
        g.all[i].1 = Power::Still(c);
        self.changed.notify_all();
        let on = |_: &mut Cpus| self.pause.load(Ordering::SeqCst);
        g = wait_while(&self.changed, g, Duration::MAX, on);
        g.all[i].1 = Power::Running;
        self.changed.notify_all();
    }

    /// Does what the guest stopped for.
    fn handle(&self, r: Regs, exit: &hv::Exit, fault: &mut Fault) -> Result<(), String> {
        let s = exit.syndrome;
        let at = exit.physical_address;
        match s >> 26 & 0x3f {
            WFX => {
                // The framework waits by itself; if it ever doesn't, not too busily.
                r.step()?;
                std::thread::sleep(Duration::from_micros(500));
                Ok(())
            }
            HVC => self.firmware(r),
            SMC => {
                r.step()?;
                self.firmware(r)
            }
            // What it was told it doesn't have; and for a program of the guest, any register that
            // isn't there.
            SVE | SME => r.undefined(),
            SYSTEM_REGISTER if r.in_program()? => r.undefined(),
            SYSTEM_REGISTER => {
                // The guest's kernel reads zero, and its writes are lost.
                let to = (s >> 5 & 31) as u32;
                if s & 1 != 0 && to != 31 {
                    r.set(to, 0)?;
                }
                r.step()
            }
            // Its memory was being replaced, and is back now: the same instruction again. If that finds
            // none either, though nothing was replaced since, there is none.
            INSTRUCTION_ABORT | DATA_ABORT if self.mem.has(at) => {
                let seen = Some((at, self.pages.replaced()));
                if std::mem::replace(fault, seen) == seen {
                    return Err(format!("its memory at {at:#x} is gone"));
                }
                Ok(())
            }
            DATA_ABORT => {
                if s & 1 << 24 == 0 {
                    return Err(format!("an access to {at:#x} that can't be followed"));
                }
                let len = 1 << (s >> 22 & 3);
                let reg = (s >> 16 & 31) as u32;
                if s & 1 << 6 != 0 {
                    let v = if reg == 31 { 0 } else { r.get(reg)? };
                    self.write(at, v & u64::MAX >> (64 - 8 * len));
                } else {
                    let v = self.read(at, len as usize);
                    if reg != 31 {
                        r.set(reg, v)?;
                    }
                }
                r.step()
            }
            class => Err(format!("exception class {class:#x}, syndrome {s:#x}")),
        }
    }

    /// PSCI: the calls a guest has to start CPUs and to end.
    fn firmware(&self, r: Regs) -> Result<(), String> {
        const VERSION: u32 = 0x8400_0000;
        const CPU_OFF: u32 = 0x8400_0002;
        const MIGRATE_INFO: u32 = 0x8400_0006;
        const SYSTEM_OFF: u32 = 0x8400_0008;
        const SYSTEM_RESET: u32 = 0x8400_0009;
        const FEATURES: u32 = 0x8400_000a;
        const CPU_ON: u32 = 0xc400_0003;
        const UNKNOWN: i64 = -1;
        let answer = match r.get(0)? as u32 {
            VERSION => 0x1_0000, // 1.0
            MIGRATE_INFO => 2,   // nothing to migrate
            FEATURES => match r.get(1)? as u32 {
                VERSION | CPU_ON | SYSTEM_OFF | SYSTEM_RESET | FEATURES => 0,
                _ => UNKNOWN,
            },
            CPU_ON => self.start_cpu(r.get(1)?, r.get(2)?, r.get(3)?),
            CPU_OFF => UNKNOWN, // never offered
            SYSTEM_OFF | SYSTEM_RESET => {
                let _ = self.end.send(End::Off);
                loop {
                    std::thread::park(); // until the process ends
                }
            }
            _ => UNKNOWN,
        };
        r.set(0, answer.cast_unsigned())
    }

    /// The guest wants the CPU with this number to start at `pc`.
    fn start_cpu(&self, number: u64, pc: u64, arg: u64) -> i64 {
        const INVALID: i64 = -2;
        const ALREADY_ON: i64 = -4;
        let mut c = lock(&self.cpus);
        match board::cpu(number).and_then(|i| c.all.get_mut(i)) {
            None => INVALID,
            Some((_, power @ Power::Off)) => {
                *power = Power::Starting(cpu::first(pc, arg));
                self.changed.notify_all();
                0
            }
            Some(_) => ALREADY_ON,
        }
    }

    fn device(&self, at: u64) -> Option<&dyn Mmio> {
        let i = at.checked_sub(VIRTIO)? / SLOT;
        self.devices.get(i as usize).map(|d| &**d)
    }

    fn read(&self, at: u64, len: usize) -> u64 {
        match at {
            SERIAL..RTC => lock(&self.serial).read(at - SERIAL).into(),
            RTC..VIRTIO => board::clock(at - RTC),
            _ => self.device(at).map_or(0, |d| d.read(at % SLOT, len)),
        }
    }

    fn write(&self, at: u64, v: u64) {
        match at {
            SERIAL..RTC => lock(&self.serial).write(at - SERIAL, v as u8),
            RTC..VIRTIO => {}
            _ => {
                if let Some(d) = self.device(at) {
                    d.write(at % SLOT, v);
                }
            }
        }
    }
}
