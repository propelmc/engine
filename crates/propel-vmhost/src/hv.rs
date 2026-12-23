//! Apple's Hypervisor.framework, as much of it as a [`crate::machine`] needs.
//!
//! It is loaded when the first VM asks for it ([`get`]) instead of being linked: the interrupt
//! controller came with macOS 15, and a program linked against it doesn't even start on an older
//! one, where `propel-engine` still has other things to do.

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

/// `hv_return_t`: 0 is success.
pub type Return = i32;
pub type Vcpu = u64;
/// An object of the framework, released with [`os_release`].
pub type Object = *mut c_void;

const FRAMEWORK: &CStr = c"/System/Library/Frameworks/Hypervisor.framework/Hypervisor";
/// `HV_DENIED`: this program isn't signed for it.
const DENIED: u32 = 0xfae9_4007;
/// `HV_UNSUPPORTED`.
const UNSUPPORTED: u32 = 0xfae9_400f;

/// Why a CPU came back from the guest (`hv_vcpu_exit_t`).
#[repr(C)]
#[derive(Debug)]
pub struct Exit {
    pub reason: u32,
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: u64,
}
pub const EXIT_CANCELED: u32 = 0;
pub const EXIT_EXCEPTION: u32 = 1;

/// General registers beyond X0–X30.
pub const PC: u32 = 31;
pub const CPSR: u32 = 34;
pub const REGS: u32 = 35;
/// Memory a guest may read, write and execute.
pub const ALL: u64 = 7;

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) -> $ret:ty,)*) => {
        /// The framework's functions.
        #[allow(missing_debug_implementations, reason = "function pointers say nothing")]
        pub struct Hv {
            $(pub $name: unsafe extern "C" fn($($arg),*) -> $ret,)*
            /// Its last argument is a SIMD vector, which only assembly can pass ([`Hv::set_vector`]).
            hv_vcpu_set_simd_fp_reg: *mut c_void,
        }

        impl Hv {
            fn load() -> Result<Hv, String> {
                // SAFETY: a system library by its full path.
                let lib = unsafe { libc::dlopen(FRAMEWORK.as_ptr(), libc::RTLD_LAZY) };
                if lib.is_null() {
                    return Err("this macOS has no Hypervisor.framework".into());
                }
                let find = |name: &'static CStr| {
                    // SAFETY: an open library and a C string.
                    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
                    if p.is_null() {
                        Err(format!("macOS 15 or newer is needed (this one has no {})", name.to_string_lossy()))
                    } else {
                        Ok(p)
                    }
                };
                // SAFETY: the framework's functions have the types declared below (its headers).
                unsafe {
                    Ok(Hv {
                        $($name: std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) -> $ret>(
                            find(name(concat!(stringify!($name), "\0")))?,
                        ),)*
                        hv_vcpu_set_simd_fp_reg: find(c"hv_vcpu_set_simd_fp_reg")?,
                    })
                }
            }
        }
    };
}

const fn name(s: &'static str) -> &'static CStr {
    match CStr::from_bytes_with_nul(s.as_bytes()) {
        Ok(c) => c,
        Err(_) => panic!("a name without its end"),
    }
}

functions! {
    hv_vm_create: fn(Object) -> Return,
    hv_vm_map: fn(*mut c_void, u64, usize, u64) -> Return,
    hv_vm_unmap: fn(u64, usize) -> Return,
    hv_vcpu_create: fn(*mut Vcpu, *mut *const Exit, Object) -> Return,
    hv_vcpu_run: fn(Vcpu) -> Return,
    hv_vcpus_exit: fn(*const Vcpu, u32) -> Return,
    hv_vcpu_get_reg: fn(Vcpu, u32, *mut u64) -> Return,
    hv_vcpu_set_reg: fn(Vcpu, u32, u64) -> Return,
    hv_vcpu_get_simd_fp_reg: fn(Vcpu, u32, *mut u128) -> Return,
    hv_vcpu_get_sys_reg: fn(Vcpu, u16, *mut u64) -> Return,
    hv_vcpu_set_sys_reg: fn(Vcpu, u16, u64) -> Return,
    hv_vcpu_get_vtimer_offset: fn(Vcpu, *mut u64) -> Return,
    hv_vcpu_set_vtimer_offset: fn(Vcpu, u64) -> Return,
    hv_vcpu_set_trap_debug_exceptions: fn(Vcpu, bool) -> Return,
    hv_vcpu_set_trap_debug_reg_accesses: fn(Vcpu, bool) -> Return,
    hv_gic_config_create: fn() -> Object,
    hv_gic_config_set_distributor_base: fn(Object, u64) -> Return,
    hv_gic_config_set_redistributor_base: fn(Object, u64) -> Return,
    hv_gic_create: fn(Object) -> Return,
    hv_gic_get_redistributor_size: fn(*mut usize) -> Return,
    hv_gic_set_spi: fn(u32, bool) -> Return,
    hv_gic_get_icc_reg: fn(Vcpu, u16, *mut u64) -> Return,
    hv_gic_set_icc_reg: fn(Vcpu, u16, u64) -> Return,
    hv_gic_state_create: fn() -> Object,
    hv_gic_state_get_size: fn(Object, *mut usize) -> Return,
    hv_gic_state_get_data: fn(Object, *mut c_void) -> Return,
    hv_gic_set_state: fn(*const c_void, usize) -> Return,
}

// SAFETY: functions of a library that is never unloaded.
unsafe impl Send for Hv {}
// SAFETY: as above.
unsafe impl Sync for Hv {}

unsafe extern "C" {
    pub fn mach_absolute_time() -> u64;
    pub fn os_release(o: Object);
}

/// The framework, loaded once.
pub fn get() -> Result<&'static Hv, String> {
    static HV: OnceLock<Result<Hv, String>> = OnceLock::new();
    HV.get_or_init(Hv::load).as_ref().map_err(Clone::clone)
}

/// Whether this Mac runs VMs at all: one that is a VM itself mostly doesn't, and one before macOS 15
/// lacks functions that they need.
pub fn supported() -> bool {
    let (mut runs, mut n) = (0i32, size_of::<i32>());
    // SAFETY: a C string, and a live number with its size.
    let r = unsafe {
        libc::sysctlbyname(
            c"kern.hv_support".as_ptr(),
            (&raw mut runs).cast(),
            &raw mut n,
            std::ptr::null_mut(),
            0,
        )
    };
    r == 0 && runs != 0 && get().is_ok()
}

/// `r` as a result; `what` says what was tried.
pub fn check(r: Return, what: &str) -> Result<(), String> {
    match r.cast_unsigned() {
        0 => Ok(()),
        DENIED => Err(format!(
            "{what}: macOS denied it: this program isn't signed for Apple's hypervisor \
             (com.apple.security.hypervisor)"
        )),
        UNSUPPORTED => Err(format!("{what}: this Mac doesn't support it")),
        e => Err(format!("{what}: error {e:#x}")),
    }
}

impl Hv {
    pub fn vector(&self, cpu: Vcpu, reg: u32) -> Result<u128, String> {
        let mut v = 0;
        // SAFETY: a CPU of the calling thread and a live, aligned place.
        check(
            unsafe { (self.hv_vcpu_get_simd_fp_reg)(cpu, reg, &raw mut v) },
            "read a vector",
        )?;
        Ok(v)
    }

    pub fn set_vector(&self, cpu: Vcpu, reg: u32, v: u128) -> Result<(), String> {
        let r: u64;
        // SAFETY: `hv_vcpu_set_simd_fp_reg(cpu, reg, v)` as the C calling convention has it: x0, w1
        // and q0, everything else that a call may change is marked so.
        unsafe {
            std::arch::asm!(
                "ldr q0, [{v}]",
                "blr {f}",
                v = in(reg) &raw const v,
                f = in(reg) self.hv_vcpu_set_simd_fp_reg,
                inout("x0") cpu => r,
                in("x1") u64::from(reg),
                clobber_abi("C"),
            );
        }
        check(r as i32, "write a vector")
    }
}

pub const MPIDR: u16 = 0xc005;
/// What a CPU has (`ID_AA64PFR0_EL1`, `ID_AA64PFR1_EL1`): SVE's field, and those that need nothing saved
/// but what is (branch targets, SSBS, CSV2).
pub const PFR0: u16 = 0xc020;
pub const PFR0_SVE: u64 = 0xf << 32;
pub const PFR1: u16 = 0xc021;
pub const PFR1_KNOWN: u64 = 0xf | 0xf << 4 | 0xf << 32;
/// `ID_AA64DFR0_EL1`: how many breakpoints (bits 12–15) and watchpoints (20–23) there are, less one.
/// Each is a pair of registers (value, control), eight numbers after the one before.
pub const DFR0: u16 = 0xc028;
pub const BREAK: u16 = 0x8004;
pub const WATCH: u16 = 0x8006;
/// What an exception changes and reads.
pub const SCTLR: u16 = 0xc080;
pub const SPSR: u16 = 0xc200;
pub const ELR: u16 = 0xc201;
pub const ESR: u16 = 0xc290;
pub const VBAR: u16 = 0xc600;

/// The EL1 state of a paused CPU beyond its general registers and its breakpoints.
pub const SYSTEM: [u16; 37] = [
    0xc080, 0xc082, 0xc100, 0xc101, 0xc102, // SCTLR, CPACR, TTBR0, TTBR1, TCR
    0xc108, 0xc109, 0xc10a, 0xc10b, 0xc110, // the pointer authentication keys: APIA, APIB, APDA (low)
    0xc111, 0xc112, 0xc113, 0xc118, 0xc119, // APDA (high), APDB, APGA
    0xc200, 0xc201, 0xc208, 0xe208, // SPSR, ELR, SP_EL0, SP_EL1
    0xc288, 0xc289, 0xc290, 0xc300, 0xc3a0, // AFSR0, AFSR1, ESR, FAR, PAR
    0xc510, 0xc518, 0xc600, 0xc681, 0xc684, // MAIR, AMAIR, VBAR, CONTEXTIDR, TPIDR_EL1
    0xc708, 0xd000, 0xde82, 0xde83, // CNTKCTL, CSSELR, TPIDR_EL0, TPIDRRO_EL0
    0xdf1a, 0xdf19, 0x8010, 0x8012, // CNTV_CVAL, CNTV_CTL, MDCCINT, MDSCR
];

/// The priorities of the interrupts a CPU is handling right now (`ICC_AP0R0_EL1`, `ICC_AP1R0_EL1`).
pub const ACTIVE: [u16; 2] = [0xc644, 0xc648];
/// Its interrupt interface, in the order it is written back: `ICC_SRE_EL1` and `ICC_CTLR_EL1` first.
pub const INTERRUPTS: [u16; 9] = [
    0xc665, 0xc664, 0xc230, 0xc643, 0xc663, 0xc644, 0xc648, 0xc666, 0xc667,
];
