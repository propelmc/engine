//! Host tools Propel shells out to: e2fsprogs (`mke2fs`, `e2fsck`, `debugfs`) and `cp`.
//!
//! An image packed by a user who isn't root (macOS) has its files handed to root afterwards
//! ([`mke2fs`]): in the guest it is the same as one root packed.

use crate::PropelError;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Where e2fsprogs may be besides `PATH`: the sbin directories `sudo` leaves out; on macOS
/// Homebrew's, which it links into no `PATH` directory (macOS has tools of the same kind).
const E2FSPROGS_DIRS: &[&str] = if cfg!(target_os = "macos") {
    &[
        "/opt/homebrew/opt/e2fsprogs/sbin",
        "/usr/local/opt/e2fsprogs/sbin",
    ]
} else {
    &["/usr/sbin", "/sbin"]
};
/// How it is installed here.
pub const E2FSPROGS_FIX: &str = if cfg!(target_os = "macos") {
    "brew install e2fsprogs"
} else {
    "sudo apt-get install e2fsprogs"
};

/// What Propel uses of e2fsprogs.
const E2FSPROGS: [&str; 5] = ["mke2fs", "debugfs", "e2fsck", "resize2fs", "dumpe2fs"];

/// An e2fsprogs binary from `PATH`, or from where it is known to be otherwise.
pub fn e2fsprogs(name: &str) -> crate::Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path).chain(E2FSPROGS_DIRS.iter().map(PathBuf::from));
    e2fsprogs_in(dirs, name, cfg!(target_os = "macos")).ok_or_else(|| PropelError::EnvUnsupported {
        message: format!("{name} not found"),
        remedy: Some(format!("install e2fsprogs (`{E2FSPROGS_FIX}`)")),
    })
}

/// `name` in the first of `dirs` that has it; with `whole`, has all of [`E2FSPROGS`]. On a Mac a lone
/// `mke2fs` is Android's (its platform tools bring one), cut down for their own use.
fn e2fsprogs_in(dirs: impl Iterator<Item = PathBuf>, name: &str, whole: bool) -> Option<PathBuf> {
    dirs.filter(|d| !whole || E2FSPROGS.iter().all(|t| d.join(t).is_file()))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Packs the tree `dir` into the new image `img` of `size_mib` MiB, made with `options`: its files
/// are root's in it, whoever runs this.
pub fn mke2fs(options: &[String], dir: &Path, img: &Path, size_mib: u64) -> crate::Result<()> {
    run(
        &e2fsprogs("mke2fs")?,
        &mke2fs_args(options, dir, img, size_mib),
        &[0],
    )?;
    if crate::is_root() {
        return Ok(());
    }
    let script = crate::fsx::temp_sibling(img);
    let _gone = crate::fsx::RemoveOnDrop::new(&script);
    std::fs::write(&script, owned_by_root(dir)?).map_err(|e| PropelError::io("write", &script, e))?;
    let args = ["-w", "-f"].map(String::from).into_iter();
    let args: Vec<String> = args
        .chain([script.display().to_string(), img.display().to_string()])
        .collect();
    run(&e2fsprogs("debugfs")?, &args, &[0]).map(drop)
}

/// `mke2fs`'s arguments for [`mke2fs`].
pub fn mke2fs_args(options: &[String], dir: &Path, img: &Path, size_mib: u64) -> Vec<String> {
    let what = [
        "-d".to_owned(),
        dir.display().to_string(),
        img.display().to_string(),
        format!("{size_mib}M"),
    ];
    options.iter().cloned().chain(what).collect()
}

/// The `debugfs` commands that give every file of the tree `dir` to root. A name `debugfs` can't
/// be told (with a quote or a line break) keeps its owner, which nothing in the guest looks at.
fn owned_by_root(dir: &Path) -> crate::Result<String> {
    let mut out = String::new();
    let mut give = |path: &str| {
        if !path.contains(['"', '\n', '\r']) {
            for field in ["uid", "gid"] {
                out.push_str(&format!("set_inode_field \"{path}\" {field} 0\n"));
            }
        }
    };
    give("/");
    let mut dirs = vec![(dir.to_path_buf(), String::new())];
    while let Some((d, at)) = dirs.pop() {
        for e in std::fs::read_dir(&d).map_err(|e| PropelError::io("read", &d, e))? {
            let e = e.map_err(|e| PropelError::io("read", &d, e))?;
            let path = format!("{at}/{}", e.file_name().to_string_lossy());
            give(&path);
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push((e.path(), path));
            }
        }
    }
    Ok(out)
}

/// Runs `bin args` to completion; its output when the exit code is one of `ok`.
pub fn run(bin: &Path, args: &[String], ok: &[i32]) -> crate::Result<Output> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| PropelError::io("run", bin, e))?;
    checked(bin, args, ok, out)
}

/// [`run`] within `timeout`: past it the process is killed and the run is a `timeout`.
pub fn run_within(bin: &Path, args: &[String], ok: &[i32], timeout: Duration) -> crate::Result<Output> {
    use std::io::Read;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| PropelError::io("run", bin, e))?;
    // Drained beside the wait, so a chatty process never blocks on a full pipe.
    let drain = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut v);
            }
            v
        })
    };
    let out = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                // The drains end with the pipes (a grandchild may hold them: never joined).
                return Err(PropelError::timeout(
                    format!("{} {}", bin.display(), args.join(" ")),
                    timeout,
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(PropelError::io("wait for", bin, e)),
        }
    };
    let out = Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    };
    checked(bin, args, ok, out)
}

fn checked(bin: &Path, args: &[String], ok: &[i32], out: Output) -> crate::Result<Output> {
    if out.status.code().is_some_and(|c| ok.contains(&c)) {
        return Ok(out);
    }
    Err(PropelError::Internal(format!(
        "{} {} failed ({}): {}",
        bin.display(),
        args.join(" "),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// An ext4 image's size in MiB: the tree rounded up to a MiB, plus `headroom_mib`.
pub fn image_mib(tree_bytes: u64, headroom_mib: u64) -> u64 {
    tree_bytes.div_ceil(1 << 20) + headroom_mib
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_tool_names_the_package() {
        let e = e2fsprogs("propel-no-such-tool").unwrap_err();
        assert_eq!(e.exit_code(), 8);
        assert!(e.to_string().contains("propel-no-such-tool not found"), "{e}");
    }

    #[test]
    fn a_lone_mke2fs_is_passed_over_on_a_mac() {
        let d = tempfile::tempdir().unwrap();
        let (android, keg) = (d.path().join("android"), d.path().join("keg"));
        for (dir, tools) in [(&android, &E2FSPROGS[..1]), (&keg, &E2FSPROGS[..])] {
            std::fs::create_dir(dir).unwrap();
            for t in tools {
                std::fs::write(dir.join(t), b"").unwrap();
            }
        }
        let find = |name, whole| e2fsprogs_in([android.clone(), keg.clone()].into_iter(), name, whole);
        assert_eq!(find("mke2fs", true), Some(keg.join("mke2fs")));
        assert_eq!(find("mke2fs", false), Some(android.join("mke2fs")));
        assert_eq!(find("e2fsck", false), Some(keg.join("e2fsck")));
        assert_eq!(find("lsattr", true), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_image_is_roots_whoever_packs_it() {
        let d = tempfile::tempdir().unwrap();
        let tree = d.path().join("tree");
        std::fs::create_dir_all(tree.join("a dir")).unwrap();
        std::fs::write(tree.join("a dir/f"), b"x").unwrap();
        std::fs::write(tree.join("quo\"te"), b"x").unwrap();
        crate::fsx::symlink("a dir/f", &tree.join("link")).unwrap();
        let script = owned_by_root(&tree).unwrap();
        let lines: std::collections::BTreeSet<&str> = script.lines().collect();
        let want = ["/", "/a dir", "/a dir/f", "/link"]
            .iter()
            .flat_map(|p| ["uid", "gid"].map(|f| format!("set_inode_field \"{p}\" {f} 0")))
            .collect::<Vec<_>>();
        assert_eq!(lines, want.iter().map(String::as_str).collect());
        if e2fsprogs("debugfs").is_err() {
            return;
        }
        let img = d.path().join("i.ext4");
        let at = img.display().to_string();
        mke2fs(&["-q", "-F", "-t", "ext4"].map(str::to_owned), &tree, &img, 8).unwrap();
        for p in ["/", "/a dir/f", "/link"] {
            let args = ["-R".to_owned(), format!("stat \"{p}\""), at.clone()];
            let out = run(&e2fsprogs("debugfs").unwrap(), &args, &[0]).unwrap();
            let out = String::from_utf8_lossy(&out.stdout).into_owned();
            let line = out.lines().find(|l| l.starts_with("User:")).unwrap();
            let ids: Vec<&str> = line.split_whitespace().collect();
            assert_eq!((ids[1], ids[3]), ("0", "0"), "{p}: {line}");
        }
        assert_eq!(
            std::fs::read_dir(d.path()).unwrap().count(),
            2,
            "nothing left behind"
        );
    }

    #[test]
    fn run_accepts_only_the_listed_exit_codes() {
        let sh = Path::new("sh");
        let args = |c: &str| vec!["-c".to_owned(), c.to_owned()];
        let out = run(sh, &args("echo hi; exit 1"), &[0, 1]).unwrap();
        assert_eq!(out.stdout, b"hi\n");
        let e = run(sh, &args("echo oops >&2; exit 2"), &[0, 1]).unwrap_err();
        assert!(
            e.to_string().contains("sh -c echo oops >&2; exit 2 failed"),
            "{e}"
        );
        assert!(e.to_string().ends_with(": oops"), "{e}");
        // Killed by a signal: no exit code, never "ok".
        assert!(run(sh, &args("kill -9 $$"), &[0]).is_err());
        let e = run(Path::new("/nonexistent/tool"), &[], &[0]).unwrap_err();
        assert!(e.to_string().contains("/nonexistent/tool"), "{e}");
    }

    #[test]
    fn run_within_kills_what_outlasts_its_timeout() {
        let sh = Path::new("sh");
        let args = |c: &str| vec!["-c".to_owned(), c.to_owned()];
        let long = Duration::from_secs(30);
        let out = run_within(sh, &args("echo hi; echo err >&2; exit 1"), &[0, 1], long).unwrap();
        assert_eq!(
            (out.stdout.as_slice(), out.stderr.as_slice()),
            (&b"hi\n"[..], &b"err\n"[..])
        );
        // More than a pipe holds, on both streams.
        let out = run_within(
            sh,
            &args("head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2"),
            &[0],
            long,
        )
        .unwrap();
        assert_eq!((out.stdout.len(), out.stderr.len()), (300_000, 300_000));
        let e = run_within(sh, &args("echo oops >&2; exit 2"), &[0], long).unwrap_err();
        assert!(e.to_string().ends_with(": oops"), "{e}");
        let t = Instant::now();
        let e = run_within(sh, &args("exec sleep 30"), &[0], Duration::from_millis(200)).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::Timeout, "{e}");
        assert!(e.to_string().contains("sleep 30"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(10), "killed, not waited for");
        let e = run_within(Path::new("/nonexistent/tool"), &[], &[0], long).unwrap_err();
        assert!(e.to_string().contains("/nonexistent/tool"), "{e}");
    }

    #[test]
    fn image_size_rounds_the_tree_up_to_a_mib() {
        assert_eq!(image_mib(0, 64), 64);
        assert_eq!(image_mib(1, 64), 65);
        assert_eq!(image_mib(1 << 20, 0), 1);
        assert_eq!(image_mib((1 << 20) + 1, 0), 2);
    }
}
