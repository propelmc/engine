//! `propel-engine vm-host` with real VMs (Apple silicon, macOS 15): guests of a few dozen
//! instructions that watch over their own state are booted, paused, snapshotted and restored several
//! times. On a Mac that runs no VMs (a CI runner is one itself) they pass without doing anything, and
//! say so.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use propel_proto::guest::SERIAL_LOG;
use propel_vmhost::client::{Error, Host, Patience};
use propel_vmhost::wire::{Backend, Disk, Reply, Spec, Start};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// An arm64 kernel image called `$name`, made of these instructions.
macro_rules! guest {
    ($name:ident: $($line:literal,)*) => {
        std::arch::global_asm!(
            concat!(".global _", stringify!($name), "_start, _", stringify!($name), "_end"),
            ".p2align 11",
            concat!("_", stringify!($name), "_start:"),
            "b 1f",
            ".long 0",
            concat!(".quad 0, _", stringify!($name), "_end - _", stringify!($name), "_start, 0, 0, 0, 0"),
            ".ascii \"ARM\\x64\"",
            ".long 0",
            "1:",
            $($line,)*
            ".p2align 4",
            concat!("_", stringify!($name), "_end:"),
        );
        fn $name() -> &'static [u8] {
            unsafe extern "C" {
                #[link_name = concat!(stringify!($name), "_start")]
                static START: u8;
                #[link_name = concat!(stringify!($name), "_end")]
                static END: u8;
            }
            // SAFETY: the two labels above, in one section and in this order.
            unsafe {
                let (a, b) = (&raw const START, &raw const END);
                std::slice::from_raw_parts(a, b.offset_from_unsigned(a))
            }
        }
    };
}

// Its first CPU prints a number every 2 ms, one more each time; its second one counts for itself.
// Before each number it checks that a vector register, a breakpoint, a megabyte of memory and its own
// page are as it left them, that no more than a second has passed, and that the other CPU goes on (it
// waits up to a second for it: the Mac may be busy); else it prints what is wrong and powers off.
guest!(counting:
    "mov x0, #(3 << 20)", // vectors on
    "msr cpacr_el1, x0",
    "isb",
    "adr x19, _counting_start",
    "add x21, x19, #0x100, lsl #12", // +1 MiB: the first CPU's counter; +16 KiB: the second's
    "add x22, x19, #0x200, lsl #12", // +2 MiB: the pattern, 1 MiB of it
    "mov x20, #0x40000000",          // the console
    "mov x1, #0",
    "2: str x1, [x22, x1]",
    "add x1, x1, #8",
    "cmp x1, #0x100, lsl #12",
    "b.ne 2b",
    "movi v8.16b, #0x55",
    "mov x8, #0x5550",
    "msr dbgbvr1_el1, x8",
    "mov w0, #0x0003", // CPU_ON
    "movk w0, #0xc400, lsl #16",
    "mov x1, #1",
    "adr x2, 9f",
    "add x3, x21, #4, lsl #12",
    "hvc #0",
    "mov w9, #'c'",
    "cbnz x0, 8f",
    "mrs x23, cntvct_el0", // when the last number was printed
    "mrs x24, cntfrq_el0",
    "mov x25, #0", // the second CPU's count then
    // Every 2 ms:
    "3: add x1, x23, x24, lsr #9",
    "4: mrs x2, cntvct_el0",
    "cmp x2, x1",
    "b.lo 4b",
    "sub x3, x2, x23",
    "mov x23, x2",
    "mov w9, #'t'",
    "cmp x3, x24",
    "b.hi 8f",
    "mov w9, #'v'",
    "mov x3, #0x5555555555555555",
    "mov x4, v8.d[0]",
    "cmp x3, x4",
    "b.ne 8f",
    "mov x4, v8.d[1]",
    "cmp x3, x4",
    "b.ne 8f",
    "mov w9, #'d'",
    "mrs x4, dbgbvr1_el1",
    "cmp x4, x8",
    "b.ne 8f",
    "mov w9, #'m'",
    "mov x1, #0",
    "5: ldr x4, [x22, x1]",
    "cmp x4, x1",
    "b.ne 8f",
    "add x1, x1, #4, lsl #12",
    "cmp x1, #0x100, lsl #12",
    "b.ne 5b",
    "mov w9, #'s'",
    "0: mrs x3, cntvct_el0",
    "sub x3, x3, x2",
    "cmp x3, x24",
    "b.hi 8f",
    "ldr x4, [x21, #0x4000]",
    "cmp x4, x25",
    "b.eq 0b",
    "mov x25, x4",
    "ldr x5, [x21]",
    "add x5, x5, #1",
    "str x5, [x21]",
    "mov x6, #32", // eight digits
    "6: sub x6, x6, #4",
    "lsr x7, x5, x6",
    "and w7, w7, #15",
    "add w7, w7, #'0'",
    "cmp w7, #'9'",
    "b.ls 7f",
    "add w7, w7, #('a' - '9' - 1)",
    "7: strb w7, [x20]",
    "cbnz x6, 6b",
    "mov w7, #'\\n'",
    "strb w7, [x20]",
    "b 3b",
    // Something is wrong: its letter, and the end.
    "8: strb w9, [x20]",
    "mov w9, #'!'",
    "strb w9, [x20]",
    "mov w0, #0x0008", // SYSTEM_OFF
    "movk w0, #0x8400, lsl #16",
    "hvc #0",
    // The second CPU, with where to count.
    "9: ldr x1, [x0]",
    "add x1, x1, #1",
    "str x1, [x0]",
    "b 9b",
);

// Its second CPU has an interrupt pending when it says `R`: the first one sent it, and nobody takes it.
// A quarter of a second later both say whether one waits for them: `n` and `P`, if all is well.
guest!(interrupted:
    "mov x20, #0x40000000",
    "mov x1, #0x10000000", // the distributor: on
    "mov w0, #0x12",
    "str w0, [x1]",
    "adr x21, _interrupted_start",
    "add x21, x21, #0x100, lsl #12",
    "mov x9, #0",
    "bl 7f",
    "mov w0, #0x0003", // CPU_ON
    "movk w0, #0xc400, lsl #16",
    "mov x1, #1",
    "adr x2, 9f",
    "mov x3, x21",
    "hvc #0",
    "2: ldr x0, [x21]",
    "cbz x0, 2b",
    "mov x0, #2", // ICC_SGI1R_EL1: interrupt 1 for CPU 1
    "movk x0, #0x100, lsl #16",
    "msr S3_0_C12_C11_5, x0",
    "isb",
    "mov w0, #'R'",
    "strb w0, [x20]",
    "mov w0, #'\\n'",
    "strb w0, [x20]",
    "mov w5, #'W'",
    "mov w6, #'n'",
    "b 5f",
    "9: mov x21, x0",
    "mov x20, #0x40000000",
    "mov x9, #1",
    "bl 7f",
    "mov x0, #1",
    "str x0, [x21]",
    "mov w5, #'P'",
    "mov w6, #'L'",
    "5: mrs x2, cntfrq_el0",
    "lsr x2, x2, #2",
    "6: mrs x3, cntvct_el0",
    "cmp x3, x2",
    "b.lo 6b",
    "mrs x4, S3_0_C12_C12_2", // ICC_HPPIR1_EL1: what waits for this CPU
    "cmp x4, #1",
    "csel w5, w5, w6, eq",
    "strb w5, [x20]",
    "3: b 3b",
    // Sets up the interrupts of CPU x9: its redistributor, found by the CPU's number, and its registers.
    "7: mov x1, #0x20000000",
    "4: ldr x2, [x1, #8]",
    "ubfx x2, x2, #32, #8",
    "cmp x2, x9",
    "b.eq 8f",
    "add x1, x1, #0x20, lsl #12",
    "b 4b",
    "8: str wzr, [x1, #0x14]",
    "add x1, x1, #0x10, lsl #12",
    "mov w0, #-1",
    "str w0, [x1, #0x80]",
    "mov w0, #2",
    "str w0, [x1, #0x100]",
    "mov x0, #1",
    "msr S3_0_C12_C12_5, x0",
    "isb",
    "mov x0, #0xf0",
    "msr S3_0_C4_C6_0, x0",
    "mov x0, #1",
    "msr S3_0_C12_C12_7, x0",
    "isb",
    "ret",
);

// Its first CPU is in the middle of an interrupt nearly all the time, while seven more just run.
guest!(busy:
    "mov x20, #0x40000000",
    "adr x0, 8f",
    "msr vbar_el1, x0",
    "mov x1, #0x10000000",
    "mov w0, #0x12",
    "str w0, [x1]",
    "mov x1, #0x20000000",
    "str wzr, [x1, #0x14]",
    "add x1, x1, #0x10, lsl #12",
    "mov w0, #-1",
    "str w0, [x1, #0x80]",
    "mov w0, #2",
    "str w0, [x1, #0x100]",
    "mov x0, #1",
    "msr S3_0_C12_C12_5, x0",
    "isb",
    "mov x0, #0xf0",
    "msr S3_0_C4_C6_0, x0",
    "mov x0, #1",
    "msr S3_0_C12_C12_7, x0",
    "isb",
    "mov x9, #1",
    "5: mov w0, #0x0003",
    "movk w0, #0xc400, lsl #16",
    "mov x1, x9",
    "adr x2, 7f",
    "hvc #0",
    "add x9, x9, #1",
    "cmp x9, #8",
    "b.ne 5b",
    "msr daifclr, #2",
    "mov w0, #'R'",
    "strb w0, [x20]",
    "2: mov x0, #1", // an interrupt for itself
    "movk x0, #0x100, lsl #16",
    "msr S3_0_C12_C11_5, x0",
    "isb",
    "mov x3, #400",
    "3: subs x3, x3, #1",
    "b.ne 3b",
    "b 2b",
    "7: b 7b",
    ".p2align 11",
    "8: b .",
    ".org 8b + 0x280", // an interrupt: 20 us
    "mrs x5, S3_0_C12_C12_0",
    "mrs x6, cntvct_el0",
    "add x6, x6, #480",
    "4: mrs x7, cntvct_el0",
    "cmp x7, x6",
    "b.lo 4b",
    "msr S3_0_C12_C12_1, x5",
    "eret",
);

// Says `R`, and after a quarter of a second starts its second CPU, which runs a program that uses a
// register no CPU has. The program's kernel says `U` if it hears of it the way it should.
guest!(late:
    "mov x20, #0x40000000",
    "mov w0, #'R'",
    "strb w0, [x20]",
    "mrs x2, cntfrq_el0",
    "lsr x2, x2, #2",
    "2: mrs x3, cntvct_el0",
    "cmp x3, x2",
    "b.lo 2b",
    "mov w0, #0x0003",
    "movk w0, #0xc400, lsl #16",
    "mov x1, #1",
    "adr x2, 9f",
    "hvc #0",
    "cbz x0, 3f",
    "mov w0, #'!'",
    "strb w0, [x20]",
    "3: b 3b",
    "9: mov x20, #0x40000000",
    "adr x0, 8f",
    "msr vbar_el1, x0",
    "adr x0, 4f",
    "msr elr_el1, x0",
    "msr spsr_el1, xzr",
    "eret",
    "4: mrs x0, S3_3_C15_C2_0",
    "b .",
    ".p2align 11",
    "8: b .",
    ".org 8b + 0x400", // from a program
    "mrs x0, esr_el1",
    "mov x1, #(1 << 25)",
    "cmp x0, x1",
    "b.ne 5f",
    "mrs x0, elr_el1",
    "adr x1, 4b",
    "cmp x0, x1",
    "b.ne 5f",
    "mov w0, #'U'",
    "strb w0, [x20]",
    "5: b 5b",
);

// Starts its CPU 0x100, the 17th, which looks for its interrupts under that number and says `Y`; 0x10 is
// nobody's. `!` if either is otherwise.
guest!(many:
    "mov x20, #0x40000000",
    "mov w0, #0x0003", // CPU_ON
    "movk w0, #0xc400, lsl #16",
    "mov x1, #0x10",
    "adr x2, 8f",
    "hvc #0",
    "cmn x0, #2", // INVALID_PARAMETERS
    "b.ne 8f",
    "mov w0, #0x0003",
    "movk w0, #0xc400, lsl #16",
    "mov x1, #0x100",
    "adr x2, 9f",
    "hvc #0",
    "cbnz x0, 8f",
    "2: b 2b",
    "8: mov x20, #0x40000000",
    "mov w0, #'!'",
    "strb w0, [x20]",
    "b 2b",
    "9: mrs x0, mpidr_el1",
    "and x0, x0, #0xffff",
    "cmp x0, #0x100",
    "b.ne 8b",
    "mov x1, #0x20000000",
    "3: ldr x2, [x1, #8]",
    "lsr x2, x2, #32",
    "add x1, x1, #0x20, lsl #12",
    "cmp x2, #0x100",
    "b.ne 3b",
    "mov x20, #0x40000000",
    "mov w0, #'Y'",
    "strb w0, [x20]",
    "b 2b",
);

const WAIT: Patience<'static> = Patience {
    most: Duration::from_secs(30),
    wanted: &|| true,
};

/// The program, signed to run VMs (`cargo build` doesn't); `None` where there are none.
static PROGRAM: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    if !propel_vmhost::supported() {
        return None;
    }
    // One place for all runs: the last one's copy is replaced, in one step.
    let to = Path::new(env!("CARGO_TARGET_TMPDIR")).join("propel-engine-signed");
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (exe, plist) = (d.path().join("propel-engine"), d.path().join("e.plist"));
    std::fs::copy(env!("CARGO_BIN_EXE_propel-engine"), &exe).unwrap();
    std::fs::write(&plist, propel_vmhost::ENTITLEMENTS).unwrap();
    let mut c = Command::new("/usr/bin/codesign");
    c.args(["--force", "--sign", "-", "--entitlements"])
        .arg(&plist)
        .arg(&exe);
    let o = c.output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    std::fs::rename(&exe, &to).unwrap();
    Some(to)
});

fn program() -> Option<&'static Path> {
    let p = PROGRAM.as_deref();
    if p.is_none() {
        // Straight to the terminal: the harness only shows what a failing test printed.
        let _ = std::io::stderr().write_all(b"skipped: this Mac runs no VMs\n");
    }
    p
}

/// A VM in a directory of its own.
struct Vm {
    dir: tempfile::TempDir,
    host: Host,
    /// Whether its first line may be the end of one that another VM began.
    clone: bool,
}

fn command(exe: &Path, dir: &Path) -> Command {
    let mut c = Command::new(exe);
    let log = std::fs::File::create(dir.join("log")).unwrap();
    c.current_dir(dir).stderr(log);
    c
}

/// How `c` ended; fails if it doesn't.
fn end(c: &mut Child) -> std::process::ExitStatus {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(s) = c.try_wait().unwrap() {
            return s;
        }
        if Instant::now() > end {
            c.kill().unwrap();
            c.wait().unwrap();
            panic!("it goes on");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn start(exe: &Path, start: Start, disks: Vec<Disk>) -> Result<Vm, Error> {
    start_as(exe, start, disks, false)
}

fn start_as(exe: &Path, start: Start, disks: Vec<Disk>, behind: bool) -> Result<Vm, Error> {
    let dir = tempfile::tempdir().unwrap();
    let spec = Spec {
        start,
        disks,
        ports: vec![25565],
        egress: false,
        behind,
    };
    let clone = matches!(spec.start, Start::Restore { .. });
    let host = Host::start(command(exe, dir.path()), &spec, WAIT, || ())?;
    Ok(Vm { dir, host, clone })
}

fn boot(exe: &Path, guest: &[u8], cpus: u32, mem_mib: u32) -> Result<Vm, Error> {
    let k = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(k.path(), guest).unwrap();
    let b = Start::Boot {
        kernel: k.path().into(),
        cmdline: "quiet".into(),
        cpus,
        mem_mib,
    };
    start(exe, b, vec![])
}

impl Vm {
    fn printed(&self) -> String {
        std::fs::read_to_string(self.dir.path().join(SERIAL_LOG)).unwrap()
    }
    /// Waits until it printed what `f` wants.
    fn prints(&self, f: impl Fn(&str) -> bool) -> String {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let s = self.printed();
            if f(&s) {
                return s;
            }
            let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap();
            assert!(self.host.ended().is_none(), "it ended: {s:?} {log}");
            assert!(Instant::now() < end, "it only printed {s:?} {log}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    /// Writes it to two new files in `dir`; how it starts again from them.
    fn snapshot(&self, dir: &Path) -> Start {
        self.host.pause(WAIT).unwrap();
        let (vmstate, mem) = (dir.join("vmstate"), dir.join("mem"));
        self.host.snapshot(vmstate.clone(), mem.clone(), WAIT).unwrap();
        Start::Restore { vmstate, mem }
    }
    /// The numbers it printed so far, once there are `n`; fails when it printed anything else.
    fn numbers(&self, n: usize) -> Vec<u32> {
        let whole = |s: &str| s.matches('\n').count();
        let skip = usize::from(self.clone);
        let s = self.prints(|s| {
            let all = s.lines().take(whole(s)).skip(skip);
            let odd: Vec<&str> = all.filter(|l| u32::from_str_radix(l, 16).is_err()).collect();
            assert!(odd.is_empty(), "it printed {odd:?}");
            whole(s) >= n + skip
        });
        let all = s.lines().take(whole(&s)).skip(skip);
        all.map(|l| u32::from_str_radix(l, 16).unwrap()).collect()
    }
}

/// Each number is one more than the one before.
fn in_order(v: &[u32]) -> bool {
    v.windows(2).all(|w| w[1] == w[0] + 1)
}

#[test]
fn clones_of_a_snapshot_go_on_where_it_was_taken() {
    let Some(exe) = program() else { return };
    let vm = boot(exe, counting(), 2, 64).unwrap();
    let v = vm.numbers(20);
    assert_eq!(v[0], 1);
    assert!(in_order(&v), "{v:?}");
    let snap = tempfile::tempdir().unwrap();
    let (state, mem) = (snap.path().join("vmstate"), snap.path().join("mem"));
    let e = vm.host.snapshot(state.clone(), mem.clone(), WAIT).unwrap_err();
    assert!(e.to_string().contains("only a paused VM"), "{e}");
    vm.host.pause(WAIT).unwrap();
    let last = vm.printed();
    let bytes = vm.host.snapshot(state.clone(), mem.clone(), WAIT).unwrap();
    // The pattern and little else.
    assert!((1 << 20..2 << 20).contains(&bytes), "{bytes}");
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(vm.printed(), last, "a paused VM stays paused");
    drop(vm);
    // The number it was at; it may have been in the middle of printing it.
    let at = last.lines().count() as u32;
    let clone = || {
        let s = Start::Restore {
            vmstate: state.clone(),
            mem: mem.clone(),
        };
        start(exe, s, vec![])
    };
    let clones: Vec<Vm> = (0..4).map(|_| clone().unwrap()).collect();
    for c in &clones {
        let first = c.numbers(1)[0];
        assert!((at..=at + 2).contains(&first), "{at} {:?}", c.printed());
    }
    // Two files are there already: neither they nor what isn't there yet are touched.
    let again = |vmstate: &Path, mem: &Path| {
        let vm = boot(exe, counting(), 2, 64).unwrap();
        vm.host.pause(WAIT).unwrap();
        let e = vm.host.snapshot(vmstate.into(), mem.into(), WAIT).unwrap_err();
        assert!(e.to_string().contains("File exists"), "{e}");
    };
    let new = snap.path().join("new");
    again(&state, &new);
    again(&new, &mem);
    assert!(!new.exists());
    // A clone of a clone, while the others go on.
    let v = clones[0].numbers(100);
    assert!(in_order(&v), "{v:?}");
    let second = tempfile::tempdir().unwrap();
    // This one's memory goes to a file made ahead, which holds the room of all of it until then.
    let ahead = std::fs::File::create_new(second.path().join("mem")).unwrap();
    assert!(propel_vmhost::take_room(&ahead, 64 << 20).unwrap());
    let room = || std::os::unix::fs::MetadataExt::blocks(&ahead.metadata().unwrap()) * 512;
    assert!(room() >= 64 << 20);
    let c = start(exe, clones[0].snapshot(second.path()), vec![]).unwrap();
    assert!(c.numbers(2)[0] >= *v.last().unwrap());
    assert!(room() < 8 << 20, "{}", room());
    // The first snapshot is what it was, whatever its clones wrote.
    let c = clone().unwrap();
    assert!(c.numbers(2)[0] <= at + 2);
    for c in &clones[1..] {
        assert!(in_order(&c.numbers(60)));
    }
}

#[test]
fn an_interrupt_on_its_way_reaches_the_same_cpu_of_every_clone() {
    let Some(exe) = program() else { return };
    let dir = tempfile::tempdir().unwrap();
    let from = loop {
        let vm = boot(exe, interrupted(), 2, 64).unwrap();
        vm.prints(|s| s.contains("R\n"));
        let d = tempfile::tempdir_in(dir.path()).unwrap().keep();
        let from = vm.snapshot(&d);
        if vm.printed() == "R\n" {
            break from;
        } // else it was too late
    };
    let clones: Vec<Vm> = (0..8)
        .map(|_| start(exe, from.clone(), vec![]).unwrap())
        .collect();
    for c in clones {
        let mut s: Vec<u8> = c.prints(|s| s.len() == 2).into();
        s.sort_unstable();
        assert_eq!(s, b"Pn");
    }
}

#[test]
fn a_guest_full_of_interrupts_is_paused_all_the_same() {
    let Some(exe) = program() else { return };
    for _ in 0..12 {
        let vm = boot(exe, busy(), 8, 64).unwrap();
        vm.prints(|s| s == "R");
        vm.host.pause(WAIT).unwrap();
    }
}

#[test]
fn a_clone_starts_what_was_off_and_its_programs_hear_of_their_mistakes() {
    let Some(exe) = program() else { return };
    let dir = tempfile::tempdir().unwrap();
    let (vm, from) = loop {
        let vm = boot(exe, late(), 2, 2048).unwrap();
        vm.prints(|s| s.starts_with('R'));
        let d = tempfile::tempdir_in(dir.path()).unwrap().keep();
        let from = vm.snapshot(&d);
        if vm.printed() == "R" {
            break (vm, from);
        } // else it was too late
    };
    // Finding out that it used next to nothing of its memory didn't take any.
    // SAFETY: a zeroed struct is a valid one, which the call fills in.
    let used = unsafe {
        let mut i: libc::rusage_info_v4 = std::mem::zeroed();
        let pid = vm.host.pid().cast_signed();
        assert_eq!(
            libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut i).cast()),
            0
        );
        i.ri_phys_footprint >> 20
    };
    assert!(used < 100, "{used} MiB");
    start(exe, from, vec![]).unwrap().prints(|s| s == "U");
}

#[test]
fn every_cpu_has_a_number_of_its_own() {
    let Some(exe) = program() else { return };
    let vm = boot(exe, many(), 17, 64).unwrap();
    assert_eq!(vm.prints(|s| !s.is_empty()), "Y");
}

/// What a VM host reads first: a VM of the `counting` guest, whose kernel is put into `dir`.
fn first_line(dir: &Path) -> String {
    let kernel = dir.join("kernel");
    std::fs::write(&kernel, counting()).unwrap();
    let spec = Spec {
        start: Start::Boot {
            kernel,
            cmdline: String::new(),
            cpus: 2,
            mem_mib: 64,
        },
        disks: vec![],
        ports: vec![],
        egress: true,
        behind: false,
    };
    serde_json::to_string(&spec).unwrap() + "\n"
}

/// Reads that the VM runs.
fn runs(out: &mut impl BufRead) {
    let mut l = String::new();
    out.read_line(&mut l).unwrap();
    let r: Reply = serde_json::from_str(&l).unwrap();
    assert_eq!(r, Reply::Ready { ports: vec![] });
}

#[test]
fn a_vm_ends_with_whoever_wanted_it() {
    let Some(exe) = program() else { return };
    let dir = tempfile::tempdir().unwrap();
    let line = first_line(dir.path());
    let host = |parent: &[&str]| {
        let mut c = command(exe, dir.path());
        c.arg(propel_vmhost::COMMAND).args(parent);
        c.stdin(Stdio::piped()).stdout(Stdio::piped());
        c.spawn().unwrap()
    };
    let me = std::process::id().to_string();
    // It stops listening to it.
    let mut c = host(&[&me]);
    let mut say = c.stdin.take().unwrap();
    say.write_all(line.as_bytes()).unwrap();
    runs(&mut BufReader::new(c.stdout.as_mut().unwrap()));
    assert!(c.try_wait().unwrap().is_none());
    drop(say);
    assert!(end(&mut c).success());
    // Before it wanted anything.
    let mut c = host(&[&me]);
    drop(c.stdin.take());
    assert!(end(&mut c).success());
    // One whose parent went before it looked has another by now, and one isn't told of any.
    let mut c = host(&["1"]);
    assert!(end(&mut c).success());
    assert_eq!(end(&mut host(&[])).code(), Some(2));
}

#[test]
fn a_vm_keeps_nothing_open_that_it_inherited() {
    let Some(exe) = program() else { return };
    let dir = tempfile::tempdir().unwrap();
    let mut host = command(Path::new("/bin/sh"), dir.path());
    // The shell's own output is open as its fourth file in the VM host, whose output is elsewhere.
    host.args(["-c", r#"exec 4>&1 >out; exec "$0" "$1" "$2""#]);
    host.arg(exe).arg(propel_vmhost::COMMAND);
    host.arg(std::process::id().to_string());
    host.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut host = host.spawn().unwrap();
    let mut out = host.stdout.take().unwrap();
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || tell.send(out.read_to_end(&mut Vec::new()).is_ok()));
    let closed = told.recv_timeout(Duration::from_secs(20));
    let still_runs = host.try_wait().unwrap().is_none();
    drop(host.stdin.take());
    assert!(end(&mut host).success());
    assert_eq!((closed, still_runs), (Ok(true), true));
}

#[test]
fn a_vm_ends_with_its_parent_though_somebody_else_has_its_input() {
    let Some(exe) = program() else { return };
    let dir = tempfile::tempdir().unwrap();
    let mut parent = command(Path::new("/bin/sh"), dir.path());
    // The shell passes its own input and output on, which are this test's.
    parent.args(["-c", r#"exec 3<&0; "$0" "$1" $$ <&3 & echo $!; wait"#]);
    parent.arg(exe).arg(propel_vmhost::COMMAND);
    parent.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut parent = parent.spawn().unwrap();
    let mut out = BufReader::new(parent.stdout.take().unwrap());
    let mut pid = String::new();
    out.read_line(&mut pid).unwrap();
    let say = parent.stdin.as_mut().unwrap();
    say.write_all(first_line(dir.path()).as_bytes()).unwrap();
    runs(&mut out);
    let say = parent.stdin.take();
    parent.kill().unwrap();
    parent.wait().unwrap();
    // Its output ends when it does.
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || tell.send(out.read_to_end(&mut Vec::new()).is_ok()));
    let over = told.recv_timeout(Duration::from_secs(20));
    if over.is_err() {
        // SAFETY: the VM host above, which still runs.
        unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
    }
    assert_eq!(over, Ok(true));
    drop(say);
}

#[test]
fn a_vm_is_told_whom_its_guest_reaches_until_it_is_paused() {
    let Some(exe) = program() else { return };
    let vm = boot(exe, counting(), 2, 64).unwrap();
    // As many as a group has, which is more than fits into a pipe at once.
    let all = (1..=254).map(|k| Backend {
        at: std::net::SocketAddrV4::new([172, 16, 1, k].into(), 25565),
        vsock: format!("../ins_{:0>200}/v.sock", k).into(),
    });
    let all: Vec<Backend> = all.collect();
    vm.host.link(all.clone(), WAIT).unwrap();
    vm.host.link(vec![], WAIT).unwrap();
    vm.numbers(20);
    vm.host.pause(WAIT).unwrap();
    vm.host.link(all, WAIT).unwrap();
}

/// How the system ranks the threads of `pid`, the highest first.
fn priorities(pid: u32) -> Vec<u32> {
    let ps = Command::new("ps")
        .args(["-M", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8(ps.stdout).unwrap();
    // `37T`: whose policy it is comes after the number.
    let rank = |l: &str| {
        l.split_whitespace()
            .find_map(|w| w.strip_suffix('T')?.parse().ok())
    };
    let mut all: Vec<u32> = text.lines().skip(1).filter_map(rank).collect();
    all.sort_unstable_by(|a, b| b.cmp(a));
    all
}

#[test]
fn a_vm_in_the_background_is_brought_forward() {
    let Some(exe) = program() else { return };
    let k = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(k.path(), counting()).unwrap();
    let b = Start::Boot {
        kernel: k.path().into(),
        cmdline: "quiet".into(),
        cpus: 2,
        mem_mib: 64,
    };
    let vm = start_as(exe, b, vec![], true).unwrap();
    vm.numbers(20);
    let slow = || {
        let all = priorities(vm.host.pid());
        all.iter().filter(|&&p| p <= 20).count()
    };
    let before = slow();
    assert!(before >= 2, "its CPUs are among {before}");
    vm.host.hurry(WAIT.most, WAIT).unwrap();
    // On a busy Mac a thread that has run a lot ranks lower for a while, whatever its class.
    let until = Instant::now() + Duration::from_secs(10);
    while slow() + 2 != before {
        assert!(Instant::now() < until, "its CPUs still wait for others");
        std::thread::sleep(Duration::from_millis(20));
    }
    vm.numbers(40);
}

#[test]
fn a_guest_with_one_cpu_says_so_and_powers_off() {
    let Some(exe) = program() else { return };
    let vm = boot(exe, counting(), 1, 64).unwrap();
    let st = vm.host.wait(Some(Duration::from_secs(10))).unwrap();
    assert!(st.success());
    assert_eq!(vm.printed(), "c!", "there is no second CPU to start");
}

#[test]
fn what_cannot_start_says_why() {
    let Some(exe) = program() else { return };
    let why = |r: Result<Vm, Error>| match r {
        Err(Error::Failed(e)) => e,
        r => panic!("{:?}", r.map(|v| v.host)),
    };
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, content: &[u8]| {
        let p = dir.path().join(name);
        std::fs::write(&p, content).unwrap();
        p
    };
    let kernel = |kernel: PathBuf| Start::Boot {
        kernel,
        cmdline: String::new(),
        cpus: 1,
        mem_mib: 64,
    };
    let e = why(start(exe, kernel("/nonexistent/kernel".into()), vec![]));
    assert!(e.starts_with("/nonexistent/kernel: No such file"), "{e}");
    let e = why(start(exe, kernel(file("k", b"#!/bin/sh")), vec![]));
    assert_eq!(e, "the kernel: it is not an arm64 kernel image");
    let disk = Disk {
        path: "/nonexistent/disk".into(),
        read_only: true,
    };
    let e = why(start(exe, kernel(file("k", counting())), vec![disk]));
    assert!(e.starts_with("/nonexistent/disk: No such file"), "{e}");
    assert_eq!(why(boot(exe, counting(), 0, 64)), "a VM has 1 to 64 CPUs, not 0");
    assert_eq!(
        why(boot(exe, counting(), 1, 0)),
        "a VM has up to 63488 MiB of memory"
    );
    assert_eq!(
        why(boot(exe, counting(), 1, 4)),
        "the kernel: it doesn't fit in 4 MiB of memory"
    );
    // Snapshots of another program, and one without its disk.
    let restore = |state: &[u8], disks| {
        let s = Start::Restore {
            vmstate: file("s", state),
            mem: file("m", b""),
        };
        why(start(exe, s, disks))
    };
    let e = restore(b"{\"format\":99}\n", vec![]);
    assert_eq!(e, "the snapshot: it has format 99, this program reads 1");
    let empty = br#"{"format":1,"memory":0,"disks":[true],"cpus":[],"devices":[],"serial":{"interrupts":0,"line":0,"empty":false},"next_port":0}
"#;
    let e = restore(empty, vec![]);
    assert_eq!(e, "the snapshot has disks [true] (read-only?), it is given []");
    // A program that isn't signed for it.
    let d = tempfile::tempdir().unwrap();
    let exe = Path::new(env!("CARGO_BIN_EXE_propel-engine"));
    let spec = Spec {
        start: kernel(file("k", counting())),
        disks: vec![],
        ports: vec![],
        egress: false,
        behind: true,
    };
    let e = Host::start(command(exe, d.path()), &spec, WAIT, || ()).unwrap_err();
    assert!(
        e.to_string().contains("isn't signed for Apple's hypervisor"),
        "{e}"
    );
}
