//! What Propel needs of a Mac (spec §5.5): Apple silicon, macOS ≥ 15 and virtual machines
//! ([`hypervisor`]). Parsing is pure; [`collect`] asks the system, and starts no process.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacFacts {
    /// `sysctl -n machdep.cpu.brand_string`, e.g. `Apple M3 Pro`.
    pub chip: Option<String>,
    /// `sysctl -n kern.osproductversion`, e.g. `15.3.1`.
    pub macos_version: Option<String>,
}

pub fn collect() -> MacFacts {
    MacFacts {
        chip: sysctl("machdep.cpu.brand_string"),
        macos_version: sysctl("kern.osproductversion"),
    }
}

/// A sysctl's string.
fn text(b: Vec<u8>) -> Option<String> {
    let s = String::from_utf8(b).ok()?;
    let s = s.trim_end_matches('\0').trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// The string the sysctl `name` has.
fn sysctl(name: &str) -> Option<String> {
    text(value(name)?)
}

/// Whether the system is short of memory, as it says itself: it compresses what programs hold, and writes
/// it to the disk.
pub fn is_short_of_memory() -> bool {
    const NORMAL: i32 = 1;
    let level = value("kern.memorystatus_vm_pressure_level");
    level
        .and_then(|b| b.try_into().ok())
        .is_some_and(|b| i32::from_ne_bytes(b) > NORMAL)
}

/// What the sysctl `name` has.
#[cfg(target_os = "macos")]
fn value(name: &str) -> Option<Vec<u8>> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut value = vec![0u8; 256];
    let mut len = value.len();
    // SAFETY: at most `len` bytes are written to `value`, and how many they were to `len`.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    value.truncate(len);
    (r == 0).then_some(value)
}

/// Only a Mac has these.
#[cfg(not(target_os = "macos"))]
fn value(_: &str) -> Option<Vec<u8>> {
    None
}

/// Whether the system runs virtual machines for this process (Hypervisor.framework).
pub fn hypervisor() -> bool {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return propel_vmhost::supported();
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    false
}

/// What is wrong with a VM of `memory_mib` on a Mac, if anything is: the VM host has a limit of its own.
pub fn too_large(memory_mib: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    let most = propel_vmhost::MOST_MEMORY_MIB;
    #[cfg(not(target_os = "macos"))]
    let most = u64::MAX;
    (u64::from(memory_mib) > most)
        .then(|| format!("vm.memory_mib: a server on macOS has up to {most} MiB, not {memory_mib}"))
}

/// Marks the directory `p`, with all it holds, as left out of the user's backups: the extended
/// attribute `tmutil addexclusion` sets, which goes with the directory wherever it is moved.
#[cfg(target_os = "macos")]
pub fn leave_out_of_backups(p: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    const NAME: &std::ffi::CStr = c"com.apple.metadata:com_apple_backup_excludeItem";
    /// The binary property list of the string `com.apple.backupd`.
    const VALUE: &[u8] = b"bplist00\x5f\x10\x11com.apple.backupd\x08\
        \0\0\0\0\0\0\x01\x01\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x1c";
    let path = std::ffi::CString::new(p.as_os_str().as_bytes())?;
    // SAFETY: both names are NUL-terminated, and the value is as long as it says.
    let r = unsafe {
        libc::setxattr(
            path.as_ptr(),
            NAME.as_ptr(),
            VALUE.as_ptr().cast(),
            VALUE.len(),
            0,
            0,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// `Apple M3 Pro` → 3. `None` for Intel or unrecognised chips.
pub fn apple_chip_generation(brand: &str) -> Option<u32> {
    let rest = brand.trim().strip_prefix("Apple M")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// `15.3.1` → (15, 3); `26` → (26, 0).
pub fn parse_version(s: &str) -> Option<(u32, u32)> {
    let mut it = s.trim().split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().map_or(Some(0), |m| m.parse().ok())?;
    Some((major, minor))
}

pub const MIN_MACOS: (u32, u32) = (15, 0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chip_generations() {
        for (brand, g) in [
            ("Apple M1", Some(1)),
            ("Apple M2 Max", Some(2)),
            ("Apple M3 Pro", Some(3)),
            ("Apple M4", Some(4)),
            ("Apple M10 Ultra", Some(10)),
            ("Intel(R) Core(TM) i9-9980HK CPU @ 2.40GHz", None),
            ("Apple Mx", None),
            ("", None),
        ] {
            assert_eq!(apple_chip_generation(brand), g, "{brand}");
        }
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("15.3.1"), Some((15, 3)));
        assert_eq!(parse_version("26"), Some((26, 0)));
        assert_eq!(parse_version("14.7\n"), Some((14, 7)));
        assert_eq!(parse_version("x.1"), None);
        assert_eq!(parse_version("15.x"), None);
    }

    #[test]
    fn collect_never_panics() {
        // Real values on macOS; all `None`/absent elsewhere.
        let f = collect();
        if cfg!(target_os = "macos") {
            assert!(f.chip.is_some(), "{f:?}");
            assert!(
                f.macos_version.as_deref().and_then(parse_version).is_some(),
                "{f:?}"
            );
            assert_eq!(sysctl("no.such.name"), None);
        } else {
            assert_eq!(f, MacFacts::default());
        }
    }

    #[test]
    fn a_sysctls_value_ends_with_a_nul() {
        assert_eq!(text(b"Apple M3 Pro\0".to_vec()).as_deref(), Some("Apple M3 Pro"));
        assert_eq!(text(b"\0".to_vec()), None);
    }

    /// The very mark `tmutil addexclusion` leaves.
    #[cfg(target_os = "macos")]
    #[test]
    fn time_machine_leaves_a_marked_directory_out() {
        let d = tempfile::tempdir().unwrap();
        let (ours, theirs) = (d.path().join("ours"), d.path().join("theirs"));
        let mark = |p: &std::path::Path| {
            let args = ["-px", "com.apple.metadata:com_apple_backup_excludeItem"];
            let out = std::process::Command::new("/usr/bin/xattr")
                .args(args)
                .arg(p)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        for p in [&ours, &theirs] {
            std::fs::create_dir(p).unwrap();
            assert_eq!(mark(p), "");
        }
        let r = std::process::Command::new("/usr/bin/tmutil")
            .arg("addexclusion")
            .arg(&theirs)
            .status();
        assert!(r.unwrap().success());
        leave_out_of_backups(&ours).unwrap();
        leave_out_of_backups(&ours).unwrap();
        assert!(!mark(&ours).is_empty());
        assert_eq!(mark(&ours), mark(&theirs));
        leave_out_of_backups(&d.path().join("absent")).unwrap_err();
    }
}
