//! The server JVM, PID 1's one long-lived child (spec §4.2 step 6).
//!
//! stdin is a pipe whose write end init holds: that is the console. stdout and stderr share one
//! pipe, drained into the [`LogStore`] by a pump thread.

use crate::logstore::{self, LogStore};
use crate::reaper::Reaper;
use propel_proto::control::{JavaState, JavaStatus};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The environment the JVM runs with: nothing inherited from the kernel's init environment.
/// `TERM=linux` is the kernel console's terminal type; Paper then colours its log, which the
/// host strips before matching `--expect`.
pub const ENV: &[(&str, &str)] = &[
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
    ("HOME", "/root"),
    ("LANG", "C.UTF-8"),
    ("TERM", "linux"),
];

/// How long a console write may wait for a JVM that stopped reading its stdin.
pub const CONSOLE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct Java {
    reaper: &'static Reaper,
    /// Set once by [`Java::start`]; read without the console lock, so a console write stuck on
    /// a wedged JVM never blocks status, reaping or power-off.
    pid: OnceLock<i32>,
    stdin: Mutex<Option<ChildStdin>>,
}

/// Writes all of `buf` to the non-blocking `fd`, waiting for room until `deadline`.
fn write_all_by(fd: BorrowedFd<'_>, mut buf: &[u8], deadline: Instant) -> io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: writes from our buffer to a descriptor we hold.
        match crate::cvt(unsafe { libc::write(fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) }) {
            Ok(n) => buf = &buf[n as usize..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the server is not reading its console",
                    ));
                }
                let mut p = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
                // SAFETY: one valid pollfd.
                unsafe { libc::poll(&raw mut p, 1, ms) };
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// How many files a server may have open. The kernel's own limit is 4096, and a server that reaches it can't write its
/// world: each region file, each player's connection and each plugin's jar is one. The JVM takes all that it may have.
const OPEN_FILES: libc::rlim_t = 65_536;

/// Lets what this process starts from now on have [`OPEN_FILES`], if it may have fewer.
fn allow_open_files() -> io::Result<()> {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a valid out-buffer.
    crate::cvt(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) })?;
    if l.rlim_max < OPEN_FILES {
        l.rlim_max = OPEN_FILES;
        // SAFETY: a valid limit.
        crate::cvt(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &l) })?;
    }
    Ok(())
}

impl Java {
    pub fn new(reaper: &'static Reaper) -> Java {
        Java {
            reaper,
            pid: OnceLock::new(),
            stdin: Mutex::new(None),
        }
    }

    fn stdin(&self) -> MutexGuard<'_, Option<ChildStdin>> {
        self.stdin.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts `argv` in `cwd`, its output pumped into `logs`. At most one start per boot.
    pub fn start(&self, argv: &[String], cwd: &Path, logs: Arc<LogStore>) -> io::Result<i32> {
        let mut stdin = self.stdin();
        if self.pid.get().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the JVM was already started",
            ));
        }
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty argv"))?;
        let (reader, writer) = io::pipe()?;
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(ENV.iter().copied())
            .stdin(Stdio::piped())
            .stdout(writer.try_clone()?)
            .stderr(writer);
        if let Err(e) = allow_open_files() {
            let _ = writeln!(
                io::stderr(),
                "propel-guest-init: more open files for the server: {e}"
            );
        }
        let mut child = self.reaper.spawn(&mut cmd)?;
        // `cmd` holds the pipe's write ends: drop it so EOF arrives when the JVM exits.
        drop(cmd);
        let pid = child.id() as i32;
        let console = child.stdin.take();
        if let Some(c) = &console {
            let fd = c.as_raw_fd();
            // SAFETY: fcntl on the pipe's write end, which we own; the JVM's read end is a
            // separate open file description and stays blocking.
            unsafe {
                libc::fcntl(
                    fd,
                    libc::F_SETFL,
                    libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
                )
            };
        }
        *stdin = console;
        let _ = self.pid.set(pid);
        std::thread::Builder::new()
            .name("paper-log".into())
            .spawn(move || logstore::pump(reader, &logs))?;
        Ok(pid)
    }

    pub fn pid(&self) -> Option<i32> {
        self.pid.get().copied()
    }

    pub fn status(&self) -> JavaStatus {
        let Some(pid) = self.pid() else {
            return JavaStatus {
                pid: None,
                state: JavaState::NotStarted,
                exit_code: None,
            };
        };
        let exit_code = self.reaper.status(pid);
        JavaStatus {
            pid: Some(pid as u32),
            state: if exit_code.is_some() {
                JavaState::Exited
            } else {
                JavaState::Running
            },
            exit_code,
        }
    }

    pub fn running_pid(&self) -> Option<i32> {
        let pid = self.pid()?;
        self.reaper.status(pid).is_none().then_some(pid)
    }

    /// Writes one console line: `NotConnected` if the JVM isn't running, `TimedOut` if it
    /// stopped reading for [`CONSOLE_TIMEOUT`].
    pub fn console(&self, line: &str) -> io::Result<()> {
        self.console_within(line, CONSOLE_TIMEOUT)
    }

    fn console_within(&self, line: &str, timeout: Duration) -> io::Result<()> {
        if self.running_pid().is_none() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let stdin = self.stdin();
        let pipe = stdin.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        write_all_by(pipe.as_fd(), &buf, Instant::now() + timeout)
    }

    /// Waits for the JVM to exit; its exit code, or `None` on timeout / never started.
    pub fn wait_exit(&self, timeout: Duration) -> Option<i32> {
        let pid = self.pid()?;
        self.reaper.wait(pid, timeout)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testkit::{fake_java, wait_for_line};

    /// A stand-in server: logs a Paper-style "Done" line, echoes console lines, exits 3 on
    /// `stop`, and prints its environment's TERM to prove the env was cleared and set.
    pub const FAKE_SERVER: &str = r#"echo "[Server thread/INFO]: Done (1.234s)! For help, type \"help\""
echo "TERM=$TERM HOME=$HOME" >&2
while read -r l; do echo "> $l"; [ "$l" = stop ] && exit 3; done"#;

    #[test]
    fn lifecycle_console_and_exit() {
        let (d, logs, java) = fake_java();
        assert_eq!(java.status().state, JavaState::NotStarted);
        assert_eq!(java.console("x").unwrap_err().kind(), io::ErrorKind::NotConnected);
        assert_eq!(java.wait_exit(Duration::ZERO), None);
        let argv: Vec<String> = ["sh", "-c", FAKE_SERVER].map(String::from).to_vec();
        let pid = java.start(&argv, d.path(), logs.clone()).unwrap();
        assert_eq!(
            java.status(),
            JavaStatus {
                pid: Some(pid as u32),
                state: JavaState::Running,
                exit_code: None
            }
        );
        assert_eq!(
            java.start(&argv, d.path(), logs.clone()).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        wait_for_line(&logs, "Done (");
        wait_for_line(&logs, "TERM=linux HOME=/root");
        java.console("list").unwrap();
        wait_for_line(&logs, "> list");
        java.console("stop").unwrap();
        assert_eq!(java.wait_exit(Duration::from_secs(10)), Some(3));
        assert_eq!(java.status().state, JavaState::Exited);
        assert_eq!(java.status().exit_code, Some(3));
        assert_eq!(java.running_pid(), None);
        assert_eq!(
            java.console("late").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        // The pump sees EOF once the JVM is gone.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !logs.is_closed() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn start_failures_are_reported() {
        let (d, logs, java) = fake_java();
        assert_eq!(
            java.start(&[], d.path(), logs.clone()).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(java.start(&["/nonexistent/java".into()], d.path(), logs).is_err());
        assert_eq!(java.status().state, JavaState::NotStarted);
    }

    #[test]
    fn a_wedged_console_times_out_without_blocking_status() {
        let (d, logs, java) = fake_java();
        let java = Arc::new(java);
        let argv: Vec<String> = ["sh", "-c", "exec sleep 30"].map(String::from).to_vec();
        java.start(&argv, d.path(), logs).unwrap();
        let w = {
            let j = java.clone();
            std::thread::spawn(move || j.console_within(&"x".repeat(1 << 20), Duration::from_millis(500)))
        };
        std::thread::sleep(Duration::from_millis(100));
        let t = Instant::now();
        assert_eq!(java.status().state, JavaState::Running);
        assert!(java.running_pid().is_some());
        assert!(
            t.elapsed() < Duration::from_millis(100),
            "status waited on the console"
        );
        assert_eq!(w.join().unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
        // SAFETY: kills the stand-in we started.
        unsafe { libc::kill(java.pid().unwrap(), libc::SIGKILL) };
    }
}
