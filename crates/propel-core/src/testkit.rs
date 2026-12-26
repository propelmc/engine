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

/// How long a test waits for the huge pages it asked for, before [`given_huge_pages`] finds out why there are none.
#[cfg(target_os = "linux")]
pub(crate) const HUGE_PAGES_WITHIN: std::time::Duration = std::time::Duration::from_secs(20);

/// Runs `test`, whose error is that it wasn't given its `n` huge pages. The kernel may have none in one piece, which
/// is no fault of what is tested: the test is skipped then. If it has them for whoever asks here, the test gets
/// another chance, as they may have come free only just now, and in the end it fails.
#[cfg(target_os = "linux")]
pub(crate) fn given_huge_pages(n: usize, test: impl Fn() -> Result<(), String>) {
    let mut missed = Vec::new();
    while missed.len() < 3 {
        let Err(why) = test() else { return };
        if !kernel_has_huge_pages(n) {
            return crate::logln!("skipped: the kernel has no {n} huge pages free ({why})");
        }
        missed.push(why);
    }
    panic!("the kernel has {n} huge pages free, and yet: {missed:?}");
}

/// Asks for them without any of the code that is tested.
#[cfg(target_os = "linux")]
fn kernel_has_huge_pages(n: usize) -> bool {
    use crate::uffd::{HUGE, MADV_COLLAPSE};
    let m = crate::thp::Mapping::new((n + 1) * HUGE as usize, crate::thp::RW).unwrap();
    (0..n).all(|k| {
        let at = m.boundary().wrapping_add(k * HUGE as usize);
        (0..20).any(|_| {
            // SAFETY: a write to a mapping of this test's own, and advice that leaves its contents as they are.
            let r = unsafe {
                at.write_volatile(1);
                libc::madvise(at.cast(), HUGE as usize, MADV_COLLAPSE)
            };
            if r != 0 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            r == 0
        })
    })
}
