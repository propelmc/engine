//! One CPU of the guest: its registers, which only the thread that made it reaches, as a snapshot keeps
//! them, and what an exception does to them.

use crate::board;
use crate::hv::{self, Hv, Vcpu, check};
use crate::state::Cpu;

/// A CPU's state as the kernel wants it at its start: EL1 with interrupts off.
const START_CPSR: u64 = 0x3c5;

/// Makes the calling thread the guest's CPU `i`; its registers, and where the framework says why it came
/// back from the guest. `behind`: it gives way to what somebody waits for ([`crate::wire::Spec::behind`]).
pub fn create(hv: &'static Hv, i: usize, behind: bool) -> Result<(Regs, *const hv::Exit), String> {
    let (mut cpu, mut exit) = (0, std::ptr::null());
    let class = if behind {
        libc::qos_class_t::QOS_CLASS_UTILITY
    } else {
        libc::qos_class_t::QOS_CLASS_USER_INITIATED
    };
    // SAFETY: live places for the answers, then calls on this thread's own new CPU.
    unsafe {
        libc::pthread_set_qos_class_self_np(class, 0);
        check(
            (hv.hv_vcpu_create)(&raw mut cpu, &raw mut exit, std::ptr::null_mut()),
            "create a CPU",
        )?;
        check(
            (hv.hv_vcpu_set_trap_debug_exceptions)(cpu, false),
            "leave debugging to the guest",
        )?;
        check(
            (hv.hv_vcpu_set_trap_debug_reg_accesses)(cpu, false),
            "leave debugging to the guest",
        )?;
    }
    let r = Regs { hv, cpu };
    r.set_system(hv::MPIDR, 0x8000_0000 | board::number(i))?;
    // Nothing with a state of its own that isn't saved (SME, MTE and whatever comes next).
    for (id, known) in [(hv::PFR0, !hv::PFR0_SVE), (hv::PFR1, hv::PFR1_KNOWN)] {
        let has = r.system(id)?.1;
        if has & !known != 0 {
            r.set_system(id, has & known)?;
        }
    }
    Ok((r, exit))
}

/// What a CPU holds that starts at `pc` with `arg`.
pub fn first(pc: u64, arg: u64) -> Cpu {
    let mut regs = vec![0; hv::REGS as usize];
    regs[0] = arg;
    regs[hv::PC as usize] = pc;
    regs[hv::CPSR as usize] = START_CPSR;
    Cpu {
        regs,
        ..Cpu::default()
    }
}

/// The registers of the calling thread's CPU, by the framework's numbers.
#[derive(Clone, Copy)]
pub struct Regs {
    hv: &'static Hv,
    pub cpu: Vcpu,
}

impl Regs {
    pub fn get(self, r: u32) -> Result<u64, String> {
        let mut v = 0;
        // SAFETY: the calling thread's CPU and a live place.
        check(
            unsafe { (self.hv.hv_vcpu_get_reg)(self.cpu, r, &raw mut v) },
            "read a register",
        )?;
        Ok(v)
    }

    pub fn set(self, r: u32, v: u64) -> Result<(), String> {
        // SAFETY: the calling thread's CPU.
        check(
            unsafe { (self.hv.hv_vcpu_set_reg)(self.cpu, r, v) },
            "write a register",
        )
    }

    /// Past the instruction it stopped at.
    pub fn step(self) -> Result<(), String> {
        self.set(hv::PC, self.get(hv::PC)? + 4)
    }

    fn system(self, r: u16) -> Result<(u16, u64), String> {
        let mut v = 0;
        // SAFETY: as in `get`.
        check(
            unsafe { (self.hv.hv_vcpu_get_sys_reg)(self.cpu, r, &raw mut v) },
            "read a system register",
        )?;
        Ok((r, v))
    }

    fn set_system(self, r: u16, v: u64) -> Result<(), String> {
        // SAFETY: as in `set`.
        check(
            unsafe { (self.hv.hv_vcpu_set_sys_reg)(self.cpu, r, v) },
            &format!("write system register {r:#x}"),
        )
    }

    /// Whether it runs a program, not the kernel.
    pub fn in_program(self) -> Result<bool, String> {
        Ok(self.get(hv::CPSR)? & 0xf == 0)
    }

    /// The instruction it stopped at doesn't exist: the guest's kernel hears of it, as from any CPU.
    pub fn undefined(self) -> Result<(), String> {
        const UNKNOWN: u64 = 1 << 25; // the class is 0, the instruction has four bytes
        const KEEPS_PAN: u64 = 1 << 23;
        const PAN: u64 = 1 << 22;
        let (at, was) = (self.get(hv::PC)?, self.get(hv::CPSR)?);
        self.set_system(hv::ELR, at)?;
        self.set_system(hv::SPSR, was)?;
        self.set_system(hv::ESR, UNKNOWN)?;
        // Where from: a program; the kernel, on either stack.
        let entry = match was & 0xf {
            0 => 0x400,
            4 => 0,
            _ => 0x200,
        };
        let pan = if self.system(hv::SCTLR)?.1 & KEEPS_PAN == 0 {
            PAN
        } else {
            was & PAN
        };
        self.set(hv::CPSR, START_CPSR | pan)?;
        self.set(hv::PC, self.system(hv::VBAR)?.1 + entry)
    }

    /// The registers a snapshot keeps: [`hv::SYSTEM`], and as many of the debug registers as there are.
    fn kept(self) -> Result<impl Iterator<Item = u16>, String> {
        let has = self.system(hv::DFR0)?.1;
        let (breaks, watches) = ((has >> 12 & 15) as u16, (has >> 20 & 15) as u16);
        let debug = move |n: u16, from: u16| (0..=n).flat_map(move |i| [from + 8 * i, from + 8 * i + 1]);
        let debug = debug(breaks, hv::BREAK).chain(debug(watches, hv::WATCH));
        Ok(hv::SYSTEM.into_iter().chain(debug))
    }

    /// All that a snapshot keeps of it.
    pub fn save(self) -> Result<Cpu, String> {
        let interrupt = |r: u16| {
            let mut v = 0;
            // SAFETY: as in `get`.
            check(
                unsafe { (self.hv.hv_gic_get_icc_reg)(self.cpu, r, &raw mut v) },
                "read an interrupt register",
            )?;
            Ok((r, v))
        };
        let vector = |r| self.hv.vector(self.cpu, r).map(|v| (v as u64, (v >> 64) as u64));
        let mut offset = 0;
        // SAFETY: as in `get`; reading the clock has no preconditions.
        let now = unsafe {
            check(
                (self.hv.hv_vcpu_get_vtimer_offset)(self.cpu, &raw mut offset),
                "read the timer",
            )?;
            hv::mach_absolute_time()
        };
        Ok(Cpu {
            regs: (0..hv::REGS)
                .map(|r| self.get(r))
                .collect::<Result<_, String>>()?,
            vectors: (0..32).map(vector).collect::<Result<_, String>>()?,
            system: self
                .kept()?
                .map(|r| self.system(r))
                .collect::<Result<_, String>>()?,
            interrupts: hv::INTERRUPTS
                .into_iter()
                .map(interrupt)
                .collect::<Result<_, String>>()?,
            counter: now.wrapping_sub(offset),
        })
    }

    /// Gives it what `c` holds. Its counter is `offset` behind the host's.
    pub fn load(self, c: &Cpu, offset: u64) -> Result<(), String> {
        // SAFETY: this thread's CPU.
        check(
            unsafe { (self.hv.hv_vcpu_set_vtimer_offset)(self.cpu, offset) },
            "set the timer",
        )?;
        for (r, v) in &c.system {
            self.set_system(*r, *v)?;
        }
        for (r, v) in &c.interrupts {
            // SAFETY: as in `set`.
            check(
                unsafe { (self.hv.hv_gic_set_icc_reg)(self.cpu, *r, *v) },
                &format!("write interrupt register {r:#x}"),
            )?;
        }
        for (r, (low, high)) in (0..).zip(&c.vectors) {
            self.hv
                .set_vector(self.cpu, r, u128::from(*low) | u128::from(*high) << 64)?;
        }
        for (r, v) in (0..).zip(&c.regs) {
            self.set(r, *v)?;
        }
        Ok(())
    }
}
