//! Child bookkeeping for PID 1.
//!
//! As PID 1, init inherits every orphan and must reap all of them (`waitpid(-1)` on SIGCHLD),
//! yet the control channel also needs the exit status of its *own* children (`exec`, `jcmd`,
//! the JVM). The [`Reaper`] reconciles the two: a child is spawned and registered under one
//! lock, and the global reap takes the same lock before it collects a zombie. So a status is
//! never lost to a race, and a child whose `exec` failed — which std or libc reaps itself inside
//! `spawn` — has been collected before the global reap can see it.
//!
//! Outside PID 1 (unit tests) the reaper runs in per-child mode: a waiter thread per registered
//! child, so it never steals another test's children.

use std::collections::HashMap;
use std::io;
use std::process::{Child, Command};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How a child ended, as a shell reports it: the exit code, or 128 + the signal number.
pub fn exit_code(raw_status: i32) -> i32 {
    if libc::WIFEXITED(raw_status) {
        libc::WEXITSTATUS(raw_status)
    } else if libc::WIFSIGNALED(raw_status) {
        128 + libc::WTERMSIG(raw_status)
    } else {
        raw_status
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// PID 1: collect every zombie in [`Reaper::reap_all`].
    Global,
    /// Wait for each registered child on its own thread.
    PerChild,
}

#[derive(Debug)]
pub struct Reaper {
    mode: Mode,
    /// pid → exit code once collected.
    children: Mutex<HashMap<i32, Option<i32>>>,
    cond: Condvar,
}

impl Reaper {
    pub fn new(mode: Mode) -> Reaper {
        Reaper {
            mode,
            children: Mutex::new(HashMap::new()),
            cond: Condvar::new(),
        }
    }

    /// A reaper that lives for the rest of the process (spawned children and their waiter
    /// threads hold `&'static` references to it).
    pub fn leaked(mode: Mode) -> &'static Reaper {
        Box::leak(Box::new(Reaper::new(mode)))
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<i32, Option<i32>>> {
        self.children.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Spawns `cmd` and registers the child before any reap can look at it.
    pub fn spawn(&'static self, cmd: &mut Command) -> io::Result<Child> {
        #[cfg(target_os = "macos")]
        only_its_own_streams(cmd);
        let mut g = self.lock();
        let child = cmd.spawn()?;
        let pid = child.id() as i32;
        g.insert(pid, None);
        drop(g);
        if self.mode == Mode::PerChild {
            std::thread::spawn(move || {
                let mut st = 0;
                // SAFETY: waits for our own registered child; `st` is a valid out-pointer.
                let r = unsafe { libc::waitpid(pid, &mut st, 0) };
                if r == pid {
                    self.record(pid, st);
                }
            });
        }
        Ok(child)
    }

    fn record(&self, pid: i32, raw: i32) {
        Self::record_in(&mut self.lock(), pid, raw);
        self.cond.notify_all();
    }

    /// Records under the caller's guard, so a reused pid can't be registered in between.
    fn record_in(g: &mut HashMap<i32, Option<i32>>, pid: i32, raw: i32) {
        if let Some(slot) = g.get_mut(&pid) {
            *slot = Some(exit_code(raw));
        }
    }

    /// PID 1's SIGCHLD handler: collects every zombie, recording registered ones. Returns how
    /// many it collected.
    #[cfg(target_os = "linux")]
    pub fn reap_all(&self) -> usize {
        let mut n = 0;
        loop {
            // SAFETY: a zeroed siginfo_t is a valid out-buffer for waitid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // Peek without collecting: the zombie stays until we hold the lock.
            // SAFETY: valid out-pointer; P_ALL ignores the id.
            let r = unsafe {
                libc::waitid(
                    libc::P_ALL,
                    0,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            // SAFETY: si_pid is valid for a CLD_* siginfo filled by waitid.
            let pid = unsafe { info.si_pid() };
            if r != 0 || pid == 0 {
                return n;
            }
            let mut g = self.lock();
            let mut st = 0;
            // SAFETY: collects that exact zombie; ECHILD if spawn's own error path got it first.
            let got = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) };
            if got == pid {
                Self::record_in(&mut g, pid, st);
                n += 1;
            }
            drop(g);
            self.cond.notify_all();
        }
    }

    /// The exit code, once the child has been collected.
    pub fn status(&self, pid: i32) -> Option<i32> {
        self.lock().get(&pid).copied().flatten()
    }

    /// Waits up to `timeout` for the child's exit code.
    pub fn wait(&self, pid: i32, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        let mut g = self.lock();
        loop {
            if let Some(Some(code)) = g.get(&pid) {
                return Some(*code);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            g = self
                .cond
                .wait_timeout(g, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Drops a collected child's record.
    pub fn forget(&self, pid: i32) {
        self.lock().remove(&pid);
    }
}

/// Makes `cmd`'s child keep its three streams only.
///
/// macOS can't open a pipe that is closed on exec from the start, so a child started in between
/// keeps the ends of another thread's. In the unit tests, all that runs this there, a stand-in for
/// the JVM that did so left the other thread's `spawn` waiting for that pipe's end for good.
#[cfg(target_os = "macos")]
fn only_its_own_streams(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: both calls are plain system calls, which a forked child may make. A number without
    // an open file is an error that changes nothing.
    unsafe {
        cmd.pre_exec(|| {
            for fd in 3..libc::getdtablesize().min(10_240) {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reaper() -> &'static Reaper {
        Reaper::leaked(Mode::PerChild)
    }

    #[test]
    fn exit_codes_follow_shell_conventions() {
        assert_eq!(exit_code(0), 0);
        assert_eq!(exit_code(3 << 8), 3);
        assert_eq!(exit_code(libc::SIGKILL), 128 + 9);
        // A stopped status (0x7f low byte) is passed through.
        assert_eq!(exit_code(0x137f), 0x137f);
    }

    #[test]
    #[allow(clippy::zombie_processes, reason = "the Reaper waits for it, not the Child")]
    fn per_child_mode_records_exit_codes() {
        let r = reaper();
        let c = r.spawn(Command::new("sh").args(["-c", "exit 7"])).unwrap();
        let pid = c.id() as i32;
        assert_eq!(r.wait(pid, Duration::from_secs(10)), Some(7));
        assert_eq!(r.status(pid), Some(7));
        r.forget(pid);
        assert_eq!(r.status(pid), None);
        // Unknown pids never resolve.
        assert_eq!(r.wait(1 << 30, Duration::from_millis(5)), None);
        // A failed exec is an error, not a registration.
        assert!(r.spawn(&mut Command::new("/nonexistent/propel-test")).is_err());
    }

    #[test]
    #[allow(clippy::zombie_processes, reason = "the Reaper waits for it, not the Child")]
    fn wait_times_out_on_a_running_child_and_signals_are_128_plus() {
        let r = reaper();
        let mut c = r.spawn(Command::new("sleep").arg("30")).unwrap();
        let pid = c.id() as i32;
        assert_eq!(r.wait(pid, Duration::from_millis(20)), None);
        c.kill().unwrap();
        assert_eq!(r.wait(pid, Duration::from_secs(10)), Some(128 + libc::SIGKILL));
    }

    /// A pipe that another thread is just opening.
    #[cfg(target_os = "macos")]
    #[test]
    #[allow(clippy::zombie_processes, reason = "the Reaper waits for it, not the Child")]
    fn a_child_keeps_no_pipe_of_another_thread() {
        use std::io::Read as _;
        use std::os::fd::FromRawFd as _;
        let mut ends = [0; 2];
        // SAFETY: a valid out-pointer for two descriptors, which only the two files below own.
        let (mut read, write) = unsafe {
            assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
            (
                std::fs::File::from_raw_fd(ends[0]),
                std::fs::File::from_raw_fd(ends[1]),
            )
        };
        let r = reaper();
        let mut c = r.spawn(Command::new("sleep").arg("30")).unwrap();
        drop(write);
        let t = Instant::now();
        assert_eq!(read.read(&mut [0]).unwrap(), 0);
        assert!(t.elapsed() < Duration::from_secs(20), "the child held the pipe");
        c.kill().unwrap();
    }

    /// Global mode collects every zombie. `waitid(P_ALL)` in the shared test process could
    /// steal another test's child, so the check re-runs this test alone in a fresh process.
    #[cfg(target_os = "linux")]
    #[test]
    #[allow(clippy::zombie_processes, reason = "reap_all collects both children")]
    fn global_mode_reaps_registered_and_unknown_children() {
        const ENV: &str = "PROPEL_TEST_GLOBAL_REAPER";
        if std::env::var_os(ENV).is_none() {
            let st = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "reaper::tests::global_mode_reaps_registered_and_unknown_children",
                ])
                .args(["--test-threads", "1", "--nocapture"])
                .env(ENV, "1")
                .status()
                .unwrap();
            assert!(st.success(), "global reaper check failed in the child process");
            return;
        }
        let r = Reaper::leaked(Mode::Global);
        let c = r.spawn(Command::new("sh").args(["-c", "exit 5"])).unwrap();
        let mine = c.id() as i32;
        // An unregistered child, as an orphan would be.
        let other = Command::new("true").spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(r.reap_all(), 2);
        assert_eq!(r.status(mine), Some(5));
        // SAFETY: plain waitpid on a pid the reaper already collected.
        let again = unsafe { libc::waitpid(other.id() as i32, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(again, -1);
        assert_eq!(r.reap_all(), 0);
    }
}
