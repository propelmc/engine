//! What the unit tests of several modules share.

/// Writes an executable script from a child process: written here, its open write fd would be
/// inherited by whatever another test thread forks meanwhile, and starting the script before
/// that child execs fails with ETXTBSY ("Text file busy").
#[cfg(unix)]
pub(crate) fn write_exe(path: &std::path::Path, body: &str) {
    use std::io::Write as _;
    let mut c = std::process::Command::new("sh")
        .args([
            "-c",
            "cat > \"$1.tmp\" && chmod 755 \"$1.tmp\" && mv \"$1.tmp\" \"$1\"",
            "sh",
        ])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
    assert!(c.wait().unwrap().success());
}

/// `AnonHugePages` of this process's mapping that holds `at`, in bytes.
#[cfg(target_os = "linux")]
pub(crate) fn huge_bytes(at: u64) -> u64 {
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let mut inside = false;
    for l in smaps.lines() {
        let range = l.split(' ').next().and_then(|r| r.split_once('-'));
        if let Some((a, b)) = range
            && let (Ok(a), Ok(b)) = (u64::from_str_radix(a, 16), u64::from_str_radix(b, 16))
        {
            inside = (a..b).contains(&at);
        } else if inside && let Some(v) = l.strip_prefix("AnonHugePages:") {
            return v.trim().trim_end_matches(" kB").parse::<u64>().unwrap() << 10;
        }
    }
    panic!("{at:#x} is in no mapping");
}
