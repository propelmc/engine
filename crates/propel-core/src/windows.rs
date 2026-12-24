//! Windows client requirements (spec §5.6): Windows 11 on x86_64 with WSL ≥ 2.0 installed — the
//! daemon runs in a WSL2 distro (`propel`), on Firecracker when Windows gives WSL2 nested
//! virtualization (`/dev/kvm`), else on gVisor. Plus what reading `wsl.exe` takes: it writes its
//! own messages in UTF-16LE (a BOM or not, `\r\n`, sometimes `\r\r\n`) unless `WSL_UTF8=1`, so
//! [`decode_output`] reads either, and [`parse_list_verbose`] reads `wsl --list --verbose`.
//!
//! Parsing is pure and tested on every platform; [`collect`] runs the commands (Windows only).

use serde::{Deserialize, Serialize};

/// Windows 11's first build: nested virtualization for WSL2 (`/dev/kvm`) needs it.
pub const MIN_WIN11_BUILD: u32 = 22000;
/// The first Windows 10 build with WSL2 (2004): below it there is no WSL2 at all.
pub const MIN_WSL2_BUILD: u32 = 19041;
/// The WSL release (the Store package, `wsl --version`) Propel needs: systemd, `--version`
/// itself and localhost forwarding of loopback listeners.
pub const MIN_WSL: (u32, u32) = (2, 0);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WinFacts {
    /// The version `cmd /c ver` prints, e.g. `10.0.22631.4602`.
    pub windows_version: Option<String>,
    /// `std::env::consts::ARCH`: what this `propel-engine.exe` is built for.
    pub arch: String,
    /// The machine Windows runs on ([`native_arch`]), when it differs from `arch` or is known:
    /// `aarch64` on Windows on Arm, where an x86_64 `propel-engine.exe` runs emulated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_arch: Option<String>,
    /// Whether `wsl.exe` runs at all (it ships with Windows, but may be absent or blocked).
    pub wsl_exe: bool,
    /// The first line of `wsl.exe --version`, e.g. `WSL version: 2.3.26.0`; `None` when it
    /// failed (no WSL installed, or the old inbox WSL, which has no `--version`).
    pub wsl: Option<String>,
}

/// `wsl.exe`'s output as text: UTF-16LE (with or without a BOM; what `wsl.exe` writes unless
/// `WSL_UTF8=1`) or UTF-8 (a Linux command's output through `wsl.exe -- …`), NULs dropped.
pub fn decode_output(b: &[u8]) -> String {
    let text = if let Some(rest) = b.strip_prefix(&[0xFF, 0xFE]) {
        utf16le(rest)
    } else if let Some(rest) = b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(rest).into_owned()
    } else if looks_utf16le(b) {
        utf16le(b)
    } else {
        String::from_utf8_lossy(b).into_owned()
    };
    text.replace('\0', "")
}

/// UTF-16LE with some ASCII in it (spaces, digits, line ends: every `wsl.exe` message has them,
/// a CJK one too): a quarter of the odd bytes or more are zero, two at least, and more of them
/// than of the even ones (UTF-8 text has no zero bytes at all, a stray NUL aside).
fn looks_utf16le(b: &[u8]) -> bool {
    let pairs = b.len() / 2;
    let zeros = |skip| {
        b[..pairs * 2]
            .iter()
            .skip(skip)
            .step_by(2)
            .filter(|&&x| x == 0)
            .count()
    };
    let (odd, even) = (zeros(1), zeros(0));
    odd >= 2 && odd * 4 >= pairs && odd > even
}

fn utf16le(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
}

/// One distro of `wsl --list --verbose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WslDistro {
    pub name: String,
    /// `Running`, `Stopped`, `Installing`, `Converting`, … (localized on a non-English Windows).
    pub state: String,
    /// 1 or 2.
    pub version: u8,
    /// Marked `*`: the default distro.
    pub default: bool,
}

impl WslDistro {
    pub fn running(&self) -> bool {
        self.state.eq_ignore_ascii_case("running")
    }

    pub fn stopped(&self) -> bool {
        self.state.eq_ignore_ascii_case("stopped")
    }
}

/// `wsl --list --verbose`, decoded ([`decode_output`]): a header line, then one line per distro,
/// `*` marking the default, `NAME STATE VERSION` in columns. Read by position, not by header
/// (which Windows localizes): the name is the first field (distro names have no spaces), the
/// version the last, the state everything between (a localized state may have spaces). Lines
/// that don't end in a version are skipped (the header, a message like "Windows Subsystem for
/// Linux has no installed distributions.").
pub fn parse_list_verbose(text: &str) -> Vec<WslDistro> {
    let mut v = Vec::new();
    for l in text.lines() {
        let l = l.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        let (default, l) = match l.strip_prefix('*') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, l),
        };
        let fields: Vec<&str> = l.split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let Ok(version) = fields[fields.len() - 1].parse::<u8>() else {
            continue;
        };
        if !matches!(version, 1 | 2) {
            continue;
        }
        v.push(WslDistro {
            name: fields[0].to_owned(),
            state: fields[1..fields.len() - 1].join(" "),
            version,
            default,
        });
    }
    v
}

/// The names `wsl --list --quiet` (or `--list --running --quiet`) prints, one per line.
pub fn parse_list_quiet(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\0'))
        .filter(|l| !l.is_empty() && !l.contains(' '))
        .map(str::to_owned)
        .collect()
}

/// `WSL version: 2.3.26.0` (or a localized `WSL-Version: 2.0.14.0`, `WSL 版本：2.3.26.0`) →
/// (2, 3): the first dotted number in the line, whatever the words and punctuation around it.
pub fn wsl_version(line: &str) -> Option<(u32, u32)> {
    line.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter(|t| t.contains('.'))
        .find_map(crate::macos::parse_version)
}

/// `Microsoft Windows [Version 10.0.22631.4602]` (any language) → `10.0.22631.4602`.
pub fn windows_version(ver: &str) -> Option<String> {
    let inner = ver.split_once('[')?.1.split_once(']')?.0;
    let v = inner.split_whitespace().last()?;
    (v.split('.').count() >= 3 && v.split('.').all(|p| p.parse::<u32>().is_ok())).then(|| v.to_owned())
}

/// The `Windows version: 10.0.26100.33828` line of `wsl --version` (its last line, localized
/// key and all) → `10.0.26100.33828`: the Windows version when `cmd /c ver` can't run (a policy
/// that disables `cmd`). The only line whose last word is a four-part all-numeric version
/// starting `10.` (the kernel's and DXCore's carry a `-` suffix).
pub fn windows_version_from_wsl(text: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| l.split_whitespace().last())
        .map(|w| w.trim_start_matches(|c: char| !c.is_ascii_digit()))
        .rfind(|w| {
            w.starts_with("10.")
                && w.split('.').count() == 4
                && w.split('.').all(|p| p.parse::<u32>().is_ok())
        })
        .map(str::to_owned)
}

/// The build number of `10.0.22631.4602` (`22631`).
pub fn build_of(version: &str) -> Option<u32> {
    version.split('.').nth(2)?.parse().ok()
}

/// A Windows program by its full path in `%SystemRoot%\System32`, never searched for: Windows
/// looks in the application's own directory first, where a `wsl.exe` planted next to a
/// downloaded `propel-engine.exe` would run in its place. The bare name when `SystemRoot` is unset
/// or the file isn't there (and elsewhere than Windows, for the tests' stubs).
pub fn system_exe(name: &str) -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .filter(|_| cfg!(windows))
        .map(|r| std::path::Path::new(&r).join("System32").join(name))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| name.into())
}

/// The machine Windows runs on, whatever this process is built for: an x86_64 `propel-engine.exe`
/// emulated on Windows on Arm says `aarch64` here (`IsWow64Process2`'s native machine).
#[cfg(windows)]
pub fn native_arch() -> Option<String> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn IsWow64Process2(process: *mut c_void, process_machine: *mut u16, native_machine: *mut u16) -> i32;
    }
    let (mut process, mut native) = (0u16, 0u16);
    // SAFETY: the pseudo-handle needs no closing; both out-pointers are valid u16s.
    let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) };
    (ok != 0).then(|| machine_name(native))
}

/// Not Windows: none.
#[cfg(not(windows))]
pub fn native_arch() -> Option<String> {
    None
}

/// An `IMAGE_FILE_MACHINE_*` value by Rust's name for it.
pub fn machine_name(m: u16) -> String {
    match m {
        0x8664 => "x86_64".into(),
        0xAA64 => "aarch64".into(),
        0x014C => "x86".into(),
        0x01C4 => "arm".into(),
        other => format!("machine 0x{other:04x}"),
    }
}

/// The facts of this Windows host. Only meaningful on Windows: elsewhere `wsl.exe` isn't found.
pub fn collect() -> WinFacts {
    use std::process::{Command, Stdio};
    let run = |prog: &str, args: &[&str]| {
        let mut c = Command::new(system_exe(prog));
        c.args(args).stdin(Stdio::null()).stderr(Stdio::null());
        c.output()
    };
    let wsl = run("wsl.exe", &["--version"]);
    let wsl_exe = wsl.is_ok();
    let wsl_text = wsl
        .ok()
        .filter(|o| o.status.success())
        .map(|o| decode_output(&o.stdout));
    let ver = run("cmd.exe", &["/c", "ver"])
        .ok()
        .and_then(|o| windows_version(&decode_output(&o.stdout)))
        .or_else(|| wsl_text.as_deref().and_then(windows_version_from_wsl));
    let wsl = wsl_text.and_then(|t| {
        t.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_owned)
    });
    WinFacts {
        windows_version: ver,
        arch: std::env::consts::ARCH.into(),
        native_arch: native_arch(),
        wsl_exe,
        wsl,
    }
}

#[cfg(test)]
mod tests;
