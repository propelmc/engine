//! Host tools Propel shells out to: e2fsprogs (`mke2fs`, `e2fsck`, `debugfs`) and `cp`.
//!
//! On Linux the e2fsprogs are the system's; on a Mac those that `setup` installed ([`look_in`]), else
//! the ones there are, Homebrew's. All run by [`e2fs`], which no variable of the user's gets past.
//!
//! An image packed by a user who isn't root (macOS) has its files handed to root afterwards
//! ([`mke2fs`]): in the guest it is the same as one root packed.

use crate::PropelError;
use crate::oom::Who;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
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
/// How the system's are installed here.
pub const E2FSPROGS_INSTALL: &str = if cfg!(target_os = "macos") {
    "brew install e2fsprogs"
} else {
    "sudo apt-get install e2fsprogs"
};

/// What Propel uses of e2fsprogs.
pub const E2FSPROGS: [&str; 5] = ["mke2fs", "debugfs", "e2fsck", "resize2fs", "dumpe2fs"];

/// Which e2fsprogs Propel uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Those `setup` installed, of this version, in this directory.
    Own { version: String, dir: PathBuf },
    /// Those the system or the user installed, in this directory.
    Installed(PathBuf),
}

impl Source {
    pub fn find() -> Option<Source> {
        Source::find_in(OWN.get().map(PathBuf::as_path))
    }

    fn find_in(own: Option<&Path>) -> Option<Source> {
        let whole = own.filter(|d| E2FSPROGS.iter().all(|t| d.join(t).is_file()));
        if let Some(dir) = whole.and_then(|link| std::fs::canonicalize(link).ok()) {
            // Named after the version and the archive's sum ([`crate::assets::AssetStore::e2fsprogs`]).
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            let version = name.rsplit_once('-').map_or(&*name, |(v, _)| v).to_owned();
            return Some(Source::Own { version, dir });
        }
        let mke2fs = installed("mke2fs")?;
        Some(Source::Installed(crate::fsx::parent_dir(&mke2fs).to_owned()))
    }

    pub fn dir(&self) -> &Path {
        match self {
            Source::Own { dir, .. } | Source::Installed(dir) => dir,
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Own { version, .. } => write!(f, "Propel's own ({version})"),
            Source::Installed(dir) => write!(f, "the installed ones ({})", dir.display()),
        }
    }
}

/// `runtime/e2fsprogs/current` of this process's home ([`look_in`]).
static OWN: OnceLock<PathBuf> = OnceLock::new();

/// Has every use of e2fsprogs in this process look first for those `setup` installs in `store`. A process
/// has one home: the first call counts.
pub fn look_in(store: &crate::assets::AssetStore) {
    let dir = store.current_e2fsprogs();
    let _ = OWN.set(std::path::absolute(&dir).unwrap_or(dir));
}

/// Where the e2fsprogs binary `name` is. To run it, use [`e2fs`].
pub fn e2fsprogs(name: &str) -> crate::Result<PathBuf> {
    // By the link, which a newer version may be behind by the time it is run.
    let own = OWN
        .get()
        .filter(|_| matches!(Source::find(), Some(Source::Own { .. })));
    let own = own
        .filter(|_| E2FSPROGS.contains(&name))
        .map(|dir| dir.join(name));
    own.or_else(|| installed(name))
        .ok_or_else(|| PropelError::EnvUnsupported {
            message: format!("{name} not found"),
            remedy: Some(if cfg!(target_os = "macos") {
                format!("`propel-engine setup` or `{E2FSPROGS_INSTALL}`")
            } else {
                format!("install e2fsprogs (`{E2FSPROGS_INSTALL}`)")
            }),
        })
}

/// Runs an e2fsprogs binary as [`run`] does, but with `PATH` and `LC_ALL=C` for its whole environment:
/// they take configuration files, options and the time from others (`MKE2FS_CONFIG`, `E2FSCK_CONFIG`,
/// `SOURCE_DATE_EPOCH`, ...), and a disk is to be the same whoever makes it.
pub fn e2fs(name: &str, args: &[String], ok: &[i32]) -> crate::Result<Output> {
    let bin = e2fsprogs(name)?;
    let mut cmd = Command::new(&bin);
    cmd.env_clear().env("LC_ALL", "C");
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    output(&mut cmd, &bin, args, ok)
}

/// Copies the file or directory `from` (absolute) of the image `img` into the directory `to`, by
/// `debugfs`' `rdump`: without mounting it, or root. One the image lacks is left absent. Whoever isn't
/// root owns the copies.
pub fn rdump(img: &Path, from: &str, to: &Path) -> crate::Result<()> {
    // It knows no other escape than quotes.
    let quoted = |p: Option<&str>| {
        p.filter(|p| !p.contains(['"', '\n', '\r']))
            .map(|p| format!("\"{p}\""))
            .ok_or_else(|| {
                PropelError::InvalidArgument(format!(
                    "debugfs can't copy {from} to {}: the path has a quote, a line break or no UTF-8",
                    to.display()
                ))
            })
    };
    let command = format!("rdump {} {}", quoted(Some(from))?, quoted(to.to_str())?);
    let out = e2fs(
        "debugfs",
        &["-R".into(), command, img.display().to_string()],
        &[0],
    )?;
    match rdump_failed(&String::from_utf8_lossy(&out.stderr), crate::is_root()) {
        Some(l) => Err(PropelError::Internal(format!(
            "debugfs, {from} of {}: {l}",
            img.display()
        ))),
        None => Ok(()),
    }
}

/// The first failure in what `rdump` said: it reports each as `rdump: …` (a file's owner, mode and times
/// as `dump_file: …`) and still exits 0. That only root may give files away is none.
fn rdump_failed(stderr: &str, root: bool) -> Option<&str> {
    let of_root = [" while changing ownership of ", " while setting permissions of "];
    stderr
        .lines()
        .filter(|l| l.starts_with("rdump: ") || l.starts_with("dump_file: "))
        .find(|l| root || !of_root.iter().any(|w| l.contains(w)))
}

/// An installed e2fsprogs binary, from `PATH` or from where it is known to be otherwise.
fn installed(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path).chain(E2FSPROGS_DIRS.iter().map(PathBuf::from));
    e2fsprogs_in(dirs, name, cfg!(target_os = "macos"))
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
    e2fs("mke2fs", &mke2fs_args(options, dir, img, size_mib), &[0])?;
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
    e2fs("debugfs", &args, &[0]).map(drop)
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
    output(&mut Command::new(bin), bin, args, ok)
}

fn output(cmd: &mut Command, bin: &Path, args: &[String], ok: &[i32]) -> crate::Result<Output> {
    let mut run = || {
        let c = cmd
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        crate::oom::mark(c.id(), Who::Helper);
        c.wait_with_output()
    };
    let out = run().map_err(|e| PropelError::io("run", bin, e))?;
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
    crate::oom::mark(child.id(), Who::Helper);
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

    /// What `setup` installed goes first, by its link, and only whole.
    #[cfg(unix)]
    #[test]
    fn propels_own_e2fsprogs_go_before_installed_ones() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::assets::AssetStore::new(d.path());
        let link = store.current_e2fsprogs();
        let dir = link.with_file_name("1.2-3-0123456789ab");
        let elsewhere = Source::find_in(None);
        assert!(!matches!(elsewhere, Some(Source::Own { .. })));
        assert_eq!(Source::find_in(Some(&link)), elsewhere, "not there");
        std::fs::create_dir_all(&dir).unwrap();
        crate::fsx::symlink("1.2-3-0123456789ab", &link).unwrap();
        for t in E2FSPROGS {
            assert_eq!(Source::find_in(Some(&link)), elsewhere, "not whole");
            std::fs::write(dir.join(t), b"").unwrap();
        }
        let own = Source::find_in(Some(&link)).unwrap();
        assert_eq!(own.to_string(), "Propel's own (1.2-3)");
        assert_eq!(own.dir(), dir.canonicalize().unwrap());
        if let Some(s) = elsewhere {
            assert!(s.to_string().starts_with("the installed ones (/"), "{s}");
            assert!(s.dir().join("mke2fs").is_file());
        }
    }

    /// A path with a space copied nothing, and `debugfs` was content.
    #[cfg(unix)]
    #[test]
    fn rdump_copies_to_any_directory_or_says_why_not() {
        let d = tempfile::tempdir().unwrap();
        let (tree, img) = (d.path().join("tree"), d.path().join("the image.ext4"));
        std::fs::create_dir_all(tree.join("a world/region")).unwrap();
        std::fs::write(tree.join("a world/region/r.mca"), b"chunks").unwrap();
        for bad in ["qu\"ote", "line\nbreak"] {
            let e = rdump(&img, "/a world", &d.path().join(bad)).unwrap_err();
            assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument, "{e}");
        }
        assert!(rdump(&img, "/a\"b", d.path()).is_err());
        if e2fsprogs("mke2fs").is_err() || e2fsprogs("debugfs").is_err() {
            return;
        }
        // With a directory that is root's, which others can't make so.
        mke2fs(&["-q", "-F", "-t", "ext4"].map(str::to_owned), &tree, &img, 8).unwrap();
        let out = d.path().join("Application Support/out");
        std::fs::create_dir_all(&out).unwrap();
        rdump(&img, "/a world", &out).unwrap();
        assert_eq!(
            std::fs::read(out.join("a world/region/r.mca")).unwrap(),
            b"chunks"
        );
        rdump(&img, "/absent", &out).unwrap();
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
        let e = rdump(&img, "/a world", &d.path().join("no such dir")).unwrap_err();
        assert!(e.to_string().contains("while statting"), "{e}");
        // What is in the way of a copy is a failure too.
        let e = rdump(&img, "/a world", &out).unwrap_err();
        assert!(e.to_string().contains("while making directory"), "{e}");
    }

    #[test]
    fn what_rdump_reports_is_a_failure_unless_it_is_roots_to_do() {
        let owner = "debugfs 1.47.4\nrdump: Operation not permitted while changing ownership of /o/d\n\
                     dump_file: Operation not permitted while setting permissions of /o/d/f";
        assert_eq!(rdump_failed(owner, false), None);
        assert!(rdump_failed(owner, true).unwrap().ends_with("ownership of /o/d"));
        let full = format!("{owner}\nrdump: No space left on device while writing file\n");
        assert_eq!(
            rdump_failed(&full, false),
            Some("rdump: No space left on device while writing file")
        );
        assert_eq!(
            rdump_failed("/nope: File not found by ext2_lookup \n", true),
            None
        );
    }

    /// `mke2fs` makes other disks by a configuration file, and all of them go by the time they are told.
    /// Run again with those variables set, as a process' own can't be changed beside other tests.
    #[cfg(unix)]
    #[test]
    fn e2fsprogs_heed_no_variable_of_the_users() {
        const INSIDE: &str = "PROPEL_TEST_E2FSPROGS_ENV";
        if e2fsprogs("mke2fs").is_err() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        if std::env::var_os(INSIDE).is_none() {
            let conf = d.path().join("mke2fs.conf");
            std::fs::write(&conf, "[defaults]\n\tinode_size = 128\n\tbase_features = none\n").unwrap();
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tool::tests::e2fsprogs_heed_no_variable_of_the_users"])
                .env(INSIDE, "1")
                .env("MKE2FS_CONFIG", &conf)
                .envs(["SOURCE_DATE_EPOCH", "E2FSPROGS_FAKE_TIME"].map(|v| (v, "86400")))
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let (tree, img) = (d.path().join("tree"), d.path().join("i.ext4"));
        std::fs::create_dir(&tree).unwrap();
        mke2fs(&["-q", "-F", "-t", "ext4"].map(str::to_owned), &tree, &img, 8).unwrap();
        let at = img.display().to_string();
        let out = e2fs("dumpe2fs", &["-h".into(), at.clone()], &[0]).unwrap();
        let header = String::from_utf8_lossy(&out.stdout).into_owned();
        let of = |key: &str| {
            let v = header.lines().find_map(|l| l.strip_prefix(key));
            v.unwrap_or_else(|| panic!("no {key} in {header}"))
                .trim()
                .to_owned()
        };
        assert_eq!(of("Inode size:"), "256");
        assert!(of("Filesystem features:").contains("metadata_csum"), "{header}");
        assert!(!of("Filesystem created:").contains("1970"), "{header}");
        // That is what they would have made of it.
        let bin = e2fsprogs("mke2fs").unwrap();
        run(
            &bin,
            &["-q", "-F", "-t", "ext4", &at, "8M"].map(str::to_owned),
            &[0],
        )
        .unwrap();
        let out = e2fs("dumpe2fs", &["-h".into(), at], &[0]).unwrap();
        let theirs = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            theirs
                .lines()
                .any(|l| l.starts_with("Inode size:") && l.ends_with("128")),
            "{theirs}"
        );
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
            let out = e2fs("debugfs", &args, &[0]).unwrap();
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
