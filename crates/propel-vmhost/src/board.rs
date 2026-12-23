//! What a guest finds, and where: its memory, its CPUs' numbers, the devices' addresses and interrupts,
//! and the device tree that tells it of them. A snapshot relies on all of it ([`crate::state::FORMAT`]).

use crate::fdt::Fdt;

/// Where the guest's memory starts.
pub const RAM: u64 = 0x8000_0000;
/// The interrupt controller: its distributor, and one redistributor after another.
pub const GICD: u64 = 0x1000_0000;
const GICD_SIZE: u64 = 0x1_0000;
pub const GICR: u64 = 0x2000_0000;
/// The console, the clock, and a page for each virtio device.
pub const SERIAL: u64 = 0x4000_0000;
pub const RTC: u64 = 0x4000_1000;
pub const VIRTIO: u64 = 0x4000_2000;
pub const SLOT: u64 = 0x1000;

/// The console's interrupt line, and virtio device `i`'s.
pub const SERIAL_LINE: u32 = 0;
pub const fn line(i: usize) -> u32 {
    1 + i as u32
}

/// The most memory a VM has: more would reach past what every Apple chip can address for a guest.
pub const MOST_MEMORY_MIB: u64 = 62 << 10;
/// The most CPUs a VM has: one redistributor each, up to the console.
pub const MOST_CPUS: usize = 64;

/// CPUs of one group: an interrupt that one CPU sends others names up to 16 of a group.
const GROUP: usize = 16;

/// The number CPU `i` says it has (`MPIDR_EL1`): its place in its group, then the group.
pub const fn number(i: usize) -> u64 {
    (((i / GROUP) << 8) | (i % GROUP)) as u64
}

/// The CPU with this [`number`], if there can be one.
pub fn cpu(number: u64) -> Option<usize> {
    (0..MOST_CPUS).find(|i| self::number(*i) == number)
}

/// The kernel image, checked: where in memory it wants to be, and how much of it it takes.
pub fn kernel(img: &[u8], memory: u64) -> Result<(u64, u64), String> {
    let at = |o: usize| {
        img.get(o..o + 8)
            .and_then(|b| b.try_into().ok())
            .map(u64::from_le_bytes)
    };
    if img.get(56..60) != Some(b"ARM\x64") {
        return Err("it is not an arm64 kernel image".into());
    }
    let (offset, size) = (at(8).unwrap_or(0), at(16).unwrap_or(0).max(img.len() as u64));
    match offset.checked_add(size) {
        // Room for the device tree after it, too.
        Some(end) if end < memory.saturating_sub(4 << 20) => Ok((offset, size)),
        _ => Err(format!("it doesn't fit in {} MiB of memory", memory >> 20)),
    }
}

/// The device tree of a machine with `cpus` CPUs, whose redistributors take `redistributors` bytes, and
/// `devices` virtio devices.
pub fn tree(cmdline: &str, memory: u64, cpus: usize, devices: usize, redistributors: u64) -> Vec<u8> {
    const INTERRUPTS: u32 = 1;
    const CLOCK: u32 = 2;
    const LEVEL: u32 = 4;
    let hz = 24_000_000;
    let mut f = Fdt::default();
    f.node("", |f| {
        f.strs("compatible", &["linux,dummy-virt"]);
        f.cells("#address-cells", &[2]);
        f.cells("#size-cells", &[2]);
        f.cells("interrupt-parent", &[INTERRUPTS]);
        f.node("chosen", |f| {
            f.strs("bootargs", &[cmdline]);
            f.strs("stdout-path", &[&format!("/uart@{SERIAL:x}")]);
        });
        f.node(&format!("memory@{RAM:x}"), |f| {
            f.strs("device_type", &["memory"]);
            f.reg(&[RAM, memory]);
        });
        f.node("cpus", |f| {
            f.cells("#address-cells", &[2]);
            f.cells("#size-cells", &[0]);
            for n in (0..cpus).map(number) {
                f.node(&format!("cpu@{n:x}"), |f| {
                    f.strs("device_type", &["cpu"]);
                    f.strs("compatible", &["arm,arm-v8"]);
                    f.strs("enable-method", &["psci"]);
                    f.reg(&[n]);
                });
            }
        });
        f.node("psci", |f| {
            f.strs("compatible", &["arm,psci-1.0", "arm,psci-0.2"]);
            f.strs("method", &["hvc"]);
        });
        f.node("intc", |f| {
            f.strs("compatible", &["arm,gic-v3"]);
            f.cells("#interrupt-cells", &[3]);
            f.cells("#address-cells", &[2]);
            f.cells("#size-cells", &[2]);
            f.flag("interrupt-controller");
            f.flag("ranges");
            f.reg(&[GICD, GICD_SIZE, GICR, redistributors]);
            f.cells("phandle", &[INTERRUPTS]);
        });
        f.node("timer", |f| {
            f.strs("compatible", &["arm,armv8-timer"]);
            f.flag("always-on");
            // Only the virtual one: a snapshot keeps no other.
            f.cells("interrupts", &[1, 11, LEVEL]);
            f.strs("interrupt-names", &["virt"]);
        });
        f.node("apb-pclk", |f| {
            f.strs("compatible", &["fixed-clock"]);
            f.cells("#clock-cells", &[0]);
            f.cells("clock-frequency", &[hz]);
            f.strs("clock-output-names", &["clk24mhz"]);
            f.cells("phandle", &[CLOCK]);
        });
        f.node(&format!("uart@{SERIAL:x}"), |f| {
            f.strs("compatible", &["ns16550a"]);
            f.reg(&[SERIAL, SLOT]);
            f.cells("clocks", &[CLOCK]);
            f.cells("clock-frequency", &[hz]);
            f.strs("clock-names", &["apb_pclk"]);
            f.cells("interrupts", &[0, SERIAL_LINE, LEVEL]);
        });
        f.node(&format!("rtc@{RTC:x}"), |f| {
            f.strs("compatible", &["arm,pl031", "arm,primecell"]);
            f.reg(&[RTC, SLOT]);
            f.cells("clocks", &[CLOCK]);
            f.strs("clock-names", &["apb_pclk"]);
        });
        for i in 0..devices {
            let at = VIRTIO + SLOT * i as u64;
            f.node(&format!("virtio_mmio@{at:x}"), |f| {
                f.strs("compatible", &["virtio,mmio"]);
                f.flag("dma-coherent");
                f.reg(&[at, SLOT]);
                f.cells("interrupts", &[0, line(i), LEVEL]);
            });
        }
    });
    f.finish()
}

/// The clock (a PL031): the time in seconds, and who it is.
pub fn clock(reg: u64) -> u64 {
    const ID: [u64; 8] = [0x31, 0x10, 0x04, 0x00, 0x0d, 0xf0, 0x05, 0xb1];
    match reg {
        0 => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        0xfe0..0x1000 => ID[(reg - 0xfe0) as usize / 4],
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_cpu_has_a_number_of_its_own() {
        assert_eq!(
            [0, 1, 15, 16, 17, 63].map(number),
            [0, 1, 15, 0x100, 0x101, 0x30f]
        );
        for i in 0..MOST_CPUS {
            assert_eq!(cpu(number(i)), Some(i));
        }
        for none in [16, 0x110, 0x400, 1 << 32, u64::MAX] {
            assert_eq!(cpu(none), None, "{none:#x}");
        }
        // The redistributors (128 KiB each) end before the console.
        assert!(GICR + MOST_CPUS as u64 * (128 << 10) <= SERIAL);
    }

    #[test]
    fn a_kernel_says_where_it_wants_to_be() {
        let mut img = vec![0; 100];
        img[8..16].copy_from_slice(&(2u64 << 20).to_le_bytes());
        img[16..24].copy_from_slice(&(20u64 << 20).to_le_bytes());
        img[56..60].copy_from_slice(b"ARM\x64");
        assert_eq!(kernel(&img, 64 << 20), Ok((2 << 20, 20 << 20)));
        // The size it says is less than it has.
        img[16..24].copy_from_slice(&1u64.to_le_bytes());
        assert_eq!(kernel(&img, 64 << 20), Ok((2 << 20, 100)));
        assert_eq!(
            kernel(&img, 6 << 20).unwrap_err(),
            "it doesn't fit in 6 MiB of memory"
        );
        img[8..16].fill(0xff);
        assert!(kernel(&img, 64 << 20).is_err());
        for other in [&img[..59], b"#!/bin/sh", b""] {
            assert_eq!(
                kernel(other, 64 << 20).unwrap_err(),
                "it is not an arm64 kernel image"
            );
        }
    }

    #[test]
    fn the_tree_names_what_there_is() {
        let t = tree("quiet", 1 << 30, 17, 2, 17 << 17);
        let has = |s: &str| t.windows(s.len()).any(|w| w == s.as_bytes());
        for s in [
            "cpu@f",
            "cpu@100",
            "memory@80000000",
            "uart@40000000",
            "virtio_mmio@40002000",
            "virtio_mmio@40003000",
            "quiet",
        ] {
            assert!(has(&format!("{s}\0")), "{s}");
        }
        assert!(!has("cpu@10\0") && !has("cpu@101") && !has("virtio_mmio@40004000"));
    }

    #[test]
    fn the_clock_tells_the_time_and_who_it_is() {
        assert!(clock(0) > 1_700_000_000);
        assert_eq!((clock(0xfe0), clock(0xffc), clock(0x10)), (0x31, 0xb1, 0));
    }
}
