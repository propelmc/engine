//! `fc-spawner` (spec §3.2): the thread that forks Firecracker.
//!
//! In the child, before `execve`: `prctl(PR_SET_PDEATHSIG, SIGKILL)`, `setns` into the slot's
//! network namespace, (optionally) joining the instance cgroup, and its [`crate::oom`] score; std's
//! `Command` has already done the `chdir` into the instance directory and moved the child into its own
//! process group, so a terminal's Ctrl-C reaches only Propel, which stops the VM in order. `PDEATHSIG`
//! fires when the *forking thread* dies, not the process — forking from a pool thread would kill VMs
//! whenever that thread retires — so every fork happens on a dedicated thread that lives exactly
//! as long as its [`Spawner`]. Each `Spawner` owns one such thread; dropping it ends the thread
//! and SIGKILLs every VM it started.

use crate::oom::Who;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

#[derive(Debug)]
pub struct SpawnSpec {
    pub exe: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// `/run/netns/<name>`: entered with `setns(CLONE_NEWNET)`.
    pub netns: Option<PathBuf>,
    /// A cgroup v2 directory the child joins (`cgroup.procs`).
    pub cgroup: Option<PathBuf>,
    /// stdout+stderr (Firecracker's serial console). `None`: `/dev/null`.
    pub output: Option<File>,
    /// When the kernel ends it, short of memory.
    pub oom: Who,
}

type Request = (SpawnSpec, Sender<io::Result<Child>>);

#[derive(Debug)]
pub struct Spawner {
    tx: Option<Sender<Request>>,
    thread: Option<JoinHandle<()>>,
}

fn spawn_one(spec: SpawnSpec, parent: libc::pid_t) -> io::Result<Child> {
    let ctx = |what: &str, p: &std::path::Path, e: io::Error| {
        io::Error::new(e.kind(), format!("{what} {}: {e}", p.display()))
    };
    let netns = spec
        .netns
        .as_ref()
        .map(|p| File::open(p).map_err(|e| ctx("open netns", p, e)))
        .transpose()?;
    let cgroup = spec
        .cgroup
        .as_ref()
        .map(|p| {
            let procs = p.join("cgroup.procs");
            OpenOptions::new()
                .write(true)
                .open(&procs)
                .map_err(|e| ctx("open", &procs, e))
        })
        .transpose()?;
    let (out, err) = match spec.output {
        Some(f) => (Stdio::from(f.try_clone()?), Stdio::from(f)),
        None => (Stdio::null(), Stdio::null()),
    };
    let mut cmd = Command::new(&spec.exe);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0);
    let netns_fd = netns.as_ref().map(AsRawFd::as_raw_fd);
    let cgroup_fd = cgroup.as_ref().map(AsRawFd::as_raw_fd);
    let mark = crate::oom::marking(spec.oom);
    // SAFETY: the closure runs between fork and exec and only makes async-signal-safe syscalls
    // (prctl, getppid, setns, open, write, close); it never allocates
    // (the forking process is multi-threaded, so the allocator's lock may be held by a thread
    // that no longer exists in the child) — every error is a raw errno.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The parent may have died between fork and prctl: then nobody would kill us.
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            if let Some(fd) = netns_fd
                && libc::setns(fd, libc::CLONE_NEWNET) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = cgroup_fd
                && libc::write(fd, b"0".as_ptr().cast(), 1) != 1
            {
                return Err(io::Error::last_os_error());
            }
            mark();
            Ok(())
        });
    }
    // The descriptors are CLOEXEC, so the child doesn't keep them; ours close on return.
    cmd.spawn().map_err(|e| ctx("spawn", &spec.exe, e))
}

impl Spawner {
    pub fn start() -> io::Result<Spawner> {
        let (tx, rx) = channel::<Request>();
        // SAFETY: getpid has no preconditions.
        let parent = unsafe { libc::getpid() };
        let thread = std::thread::Builder::new()
            .name("fc-spawner".into())
            .spawn(move || {
                for (spec, reply) in rx {
                    let _ = reply.send(spawn_one(spec, parent));
                }
            })?;
        Ok(Spawner {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    /// Forks `spec` on the spawner thread.
    pub fn spawn(&self, spec: SpawnSpec) -> io::Result<Child> {
        let (rtx, rrx) = channel();
        let gone = || io::Error::other("the fc-spawner thread is gone");
        self.tx
            .as_ref()
            .ok_or_else(gone)?
            .send((spec, rtx))
            .map_err(|_| gone())?;
        rrx.recv().map_err(|_| gone())?
    }
}

impl Drop for Spawner {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn spec(exe: &str, args: &[&str]) -> SpawnSpec {
        SpawnSpec {
            exe: exe.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: std::env::temp_dir(),
            netns: None,
            cgroup: None,
            output: None,
            oom: Who::Helper,
        }
    }

    /// A process is gone once it no longer exists or is a zombie nobody reaped.
    fn is_dead(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(s) => s
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z') || rest.starts_with('X')),
        }
    }

    #[test]
    fn children_start_in_the_cwd_with_output_a_clean_signal_mask_and_their_oom_score() {
        let s = Spawner::start().unwrap();
        let d = tempfile::tempdir().unwrap();
        let mut sp = spec(
            "sh",
            &[
                "-c",
                "grep '^SigBlk' /proc/self/status; cat /proc/$$/oom_score_adj; pwd; echo err >&2",
            ],
        );
        sp.cwd = d.path().to_path_buf();
        sp.output = Some(File::create(d.path().join("out")).unwrap());
        assert!(s.spawn(sp).unwrap().wait().unwrap().success());
        let text = std::fs::read_to_string(d.path().join("out")).unwrap();
        assert!(
            text.contains(&d.path().canonicalize().unwrap().display().to_string()),
            "{text}"
        );
        assert!(text.contains("SigBlk:\t0000000000000000\n1000\n"), "{text}");
        assert!(text.ends_with("err\n"), "stderr shares the output: {text}");
    }

    #[test]
    fn children_get_their_own_process_group() {
        let s = Spawner::start().unwrap();
        let d = tempfile::tempdir().unwrap();
        let mut sp = spec("sh", &["-c", "cut -d' ' -f5 /proc/$$/stat; echo $$"]);
        sp.output = Some(File::create(d.path().join("out")).unwrap());
        assert!(s.spawn(sp).unwrap().wait().unwrap().success());
        let text = std::fs::read_to_string(d.path().join("out")).unwrap();
        let v: Vec<&str> = text.split_whitespace().collect();
        assert_eq!(v.len(), 2, "{text}");
        assert_eq!(v[0], v[1], "the child leads its own group: {text}");
        // SAFETY: getpgrp has no preconditions.
        assert_ne!(v[0], unsafe { libc::getpgrp() }.to_string());
    }

    #[test]
    fn spawn_errors_name_the_path() {
        let s = Spawner::start().unwrap();
        let e = s.spawn(spec("/nonexistent/firecracker", &[])).unwrap_err();
        assert!(e.to_string().contains("spawn /nonexistent/firecracker"), "{e}");
        let mut sp = spec("true", &[]);
        sp.netns = Some("/nonexistent/netns".into());
        assert!(
            s.spawn(sp)
                .unwrap_err()
                .to_string()
                .starts_with("open netns /nonexistent/netns")
        );
        let mut sp = spec("true", &[]);
        sp.cgroup = Some("/nonexistent/cg".into());
        assert!(
            s.spawn(sp)
                .unwrap_err()
                .to_string()
                .starts_with("open /nonexistent/cg/cgroup.procs")
        );
    }

    #[test]
    fn setns_failure_aborts_the_spawn() {
        // A regular file is not a namespace: setns fails with EINVAL in the child.
        let f = tempfile::NamedTempFile::new().unwrap();
        let s = Spawner::start().unwrap();
        let mut sp = spec("true", &[]);
        sp.netns = Some(f.path().to_path_buf());
        assert!(s.spawn(sp).is_err());
    }

    #[test]
    fn a_dropped_spawner_refuses_and_kills_its_children() {
        let s = Spawner::start().unwrap();
        let c = s.spawn(spec("sleep", &["30"])).unwrap();
        let pid = c.id();
        drop(s);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !is_dead(pid) {
            assert!(Instant::now() < deadline, "pid {pid} survived its spawner thread");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(c);
        let dead = Spawner {
            tx: None,
            thread: None,
        };
        assert!(
            dead.spawn(spec("true", &[]))
                .unwrap_err()
                .to_string()
                .contains("gone")
        );
    }

    /// Spec §3.2: SIGKILL of the parent process leaves 0 children within 1 s. The parent is this
    /// test binary re-run as a helper that spawns `sleep`, prints its pid, and waits to be killed.
    #[test]
    #[allow(
        clippy::disallowed_macros,
        reason = "the helper's stdout is what the parent test reads"
    )]
    fn sigkilling_the_parent_kills_every_child_within_one_second() {
        const ENV: &str = "PROPEL_TEST_PDEATHSIG_PARENT";
        if std::env::var_os(ENV).is_some() {
            let s = Spawner::start().unwrap();
            let kids: Vec<Child> = (0..3).map(|_| s.spawn(spec("sleep", &["60"])).unwrap()).collect();
            for k in &kids {
                println!("child {}", k.id());
            }
            println!("ready");
            std::thread::sleep(Duration::from_secs(60));
            return;
        }
        let mut parent = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fc::spawner::tests::sigkilling_the_parent_kills_every_child_within_one_second",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(ENV, "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = io::BufReader::new(parent.stdout.take().unwrap());
        let mut kids = Vec::new();
        loop {
            let mut l = String::new();
            assert!(
                io::BufRead::read_line(&mut out, &mut l).unwrap() > 0,
                "the helper exited early"
            );
            // libtest prints "test <name> ... " without a newline before the body runs.
            if let Some(i) = l.find("child ") {
                kids.push(l[i + 6..].trim().parse::<u32>().unwrap());
            }
            if l.trim_end().ends_with("ready") {
                break;
            }
        }
        assert_eq!(kids.len(), 3);
        assert!(kids.iter().all(|&k| !is_dead(k)));
        parent.kill().unwrap(); // SIGKILL
        let t = Instant::now();
        parent.wait().unwrap();
        while !kids.iter().all(|&k| is_dead(k)) {
            assert!(t.elapsed() < Duration::from_secs(1), "orphans survived: {kids:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
