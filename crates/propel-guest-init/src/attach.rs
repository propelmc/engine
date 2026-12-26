//! Diagnostic commands for the server's JVM, by the protocol that `jcmd` speaks: a Unix socket the JVM
//! opens when it is asked to. `jcmd` is itself a JVM, which needs memory just when a small guest has none
//! left, and a moment to start.
//!
//! The JVM listens on `/tmp/.java_pid<pid>` once it got a SIGQUIT while a file `.attach_pid<pid>` was
//! there. Each command is a connection of its own: the protocol's version, the operation and three
//! arguments, each with a NUL after it; the answer is a line with `0` or an error's number, then text.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a JVM may take to open its socket (`jcmd` gives it as long).
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(5);
/// The most of an answer that is read.
const MAX_ANSWER: u64 = 64 << 10;

/// Where a JVM is asked, injectable for tests.
#[derive(Debug, Clone)]
pub struct Attach {
    /// The JVM's directory for temporary files, which no option of it changes.
    pub tmp: PathBuf,
    pub proc: PathBuf,
}

impl Default for Attach {
    fn default() -> Self {
        Attach {
            tmp: "/tmp".into(),
            proc: "/proc".into(),
        }
    }
}

impl Attach {
    /// Runs `command` in the JVM `pid`, to its end, within `timeout`.
    pub fn run(&self, pid: i32, command: &str, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut s = self.connect(pid, deadline)?;
        let failed = |e: io::Error| match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                format!("{command} still ran after {} s", timeout.as_secs())
            }
            _ => format!("{command}: {e}"),
        };
        let left = deadline.saturating_duration_since(Instant::now()).max(POLL);
        s.set_read_timeout(Some(left))
            .and_then(|()| s.set_write_timeout(Some(left)))
            .and_then(|()| s.write_all(format!("1\0jcmd\0{command}\0\0\0").as_bytes()))
            .map_err(failed)?;
        let mut answer = Vec::new();
        s.take(MAX_ANSWER).read_to_end(&mut answer).map_err(failed)?;
        let answer = String::from_utf8_lossy(&answer);
        match answer.split_once('\n') {
            Some(("0", _)) => Ok(()),
            Some((code, text)) => Err(format!("{command} failed ({code}): {}", text.trim_end())),
            None => Err(format!("{command}: the JVM ended without an answer")),
        }
    }

    fn connect(&self, pid: i32, deadline: Instant) -> Result<UnixStream, String> {
        let socket = self.tmp.join(format!(".java_pid{pid}"));
        if !socket.exists() {
            self.open(pid, &socket, deadline.min(Instant::now() + OPEN_TIMEOUT))?;
        }
        UnixStream::connect(&socket).map_err(|e| format!("connect {}: {e}", socket.display()))
    }

    /// Has the JVM open its `socket`.
    fn open(&self, pid: i32, socket: &Path, deadline: Instant) -> Result<(), String> {
        if !self.takes_quit(pid) {
            return Err("the JVM takes no commands (has it just ended?)".into());
        }
        let ask = self.tmp.join(format!(".attach_pid{pid}"));
        std::fs::write(&ask, "").map_err(|e| format!("create {}: {e}", ask.display()))?;
        // SAFETY: a signal to the child, which PID 1 hasn't reaped, so the pid is still its.
        let sent = crate::cvt(unsafe { libc::kill(pid, libc::SIGQUIT) });
        let opened = loop {
            match &sent {
                Err(e) => break Err(format!("signal the JVM: {e}")),
                Ok(_) if socket.exists() => break Ok(()),
                Ok(_) if !self.takes_quit(pid) => break Err("the JVM ended".into()),
                Ok(_) if Instant::now() >= deadline => {
                    break Err(
                        "the JVM didn't open its socket for commands in time (does it run with \
                               -XX:+DisableAttachMechanism?)"
                            .into(),
                    );
                }
                Ok(_) => std::thread::sleep(POLL),
            }
        };
        let _ = std::fs::remove_file(&ask);
        opened
    }

    /// Whether the process handles SIGQUIT, which ends one that doesn't.
    fn takes_quit(&self, pid: i32) -> bool {
        let status = std::fs::read_to_string(self.proc.join(pid.to_string()).join("status"));
        status.is_ok_and(|s| catches(&s, libc::SIGQUIT))
    }
}

/// Whether a `/proc/<pid>/status` says that `signal` is caught.
fn catches(status: &str, signal: i32) -> bool {
    status
        .lines()
        .find_map(|l| l.strip_prefix("SigCgt:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask & (1 << (signal - 1)) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::jvm;
    use std::os::unix::net::UnixListener;
    use std::process::{Child, Command, Stdio};

    const SOON: Duration = Duration::from_secs(10);

    fn attach(dir: &Path) -> Attach {
        Attach {
            tmp: dir.to_path_buf(),
            proc: dir.join("proc"),
        }
    }

    /// A process that does `on_quit` at a SIGQUIT, and what `/proc` says of it.
    fn process(dir: &Path, on_quit: &str) -> Child {
        let script = format!("trap '{on_quit}' QUIT; echo up; while :; do sleep 0.01; done");
        let mut c = Command::new("sh")
            .args(["-c", &script])
            .current_dir(dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdout.take().unwrap().read_exact(&mut [0; 3]).unwrap();
        says(dir, c.id() as i32, "0000000000000004");
        c
    }

    fn says(dir: &Path, pid: i32, caught: &str) {
        let of = dir.join("proc").join(pid.to_string());
        std::fs::create_dir_all(&of).unwrap();
        std::fs::write(of.join("status"), format!("Name:\tjava\nSigCgt:\t{caught}\n")).unwrap();
    }

    #[test]
    fn a_jvm_opens_its_socket_when_it_is_asked_to_and_answers() {
        let d = tempfile::tempdir().unwrap();
        // The file is there when the signal comes.
        let mut c = process(d.path(), "ls -A | grep attach_pid > asked");
        let pid = c.id() as i32;
        let dir = d.path().to_path_buf();
        let opens = std::thread::spawn(move || {
            while !std::fs::read_to_string(dir.join("asked")).is_ok_and(|a| a.ends_with('\n')) {
                std::thread::sleep(POLL);
            }
            jvm(&dir, pid, |command| match command {
                "GC.run" => "0\nCommand executed successfully\n".into(),
                "none" => String::new(),
                _ => "1\njava.lang.IllegalArgumentException: Unknown diagnostic command\n".into(),
            })
        });
        let a = attach(d.path());
        assert_eq!(a.run(pid, "GC.run", SOON), Ok(()));
        let asked = opens.join().unwrap();
        assert_eq!(
            std::fs::read_to_string(d.path().join("asked")).unwrap(),
            format!(".attach_pid{pid}\n")
        );
        assert!(!d.path().join(format!(".attach_pid{pid}")).exists());
        c.kill().unwrap();
        c.wait().unwrap();
        // It is open from then on: no other signal.
        assert_eq!(
            a.run(pid, "GC.ran", SOON).unwrap_err(),
            "GC.ran failed (1): java.lang.IllegalArgumentException: Unknown diagnostic command"
        );
        assert!(
            a.run(pid, "none", SOON)
                .unwrap_err()
                .ends_with("without an answer")
        );
        assert_eq!(*asked.lock().unwrap(), ["GC.run", "GC.ran", "none"]);
    }

    #[test]
    fn a_jvm_that_does_not_answer_is_given_up() {
        let d = tempfile::tempdir().unwrap();
        let a = attach(d.path());
        // One that a SIGQUIT would end, and one that isn't there.
        says(d.path(), 7, "0000000180000003");
        for pid in [7, 8] {
            let e = a.run(pid, "GC.run", SOON).unwrap_err();
            assert!(e.contains("takes no commands"), "{e}");
        }
        // One that opens no socket.
        let mut c = process(d.path(), ":");
        let pid = c.id() as i32;
        let e = a.run(pid, "GC.run", Duration::from_millis(50)).unwrap_err();
        assert!(e.contains("in time (does it run with"), "{e}");
        assert!(!d.path().join(format!(".attach_pid{pid}")).exists());
        // One that ends instead.
        let gone = d.path().join("proc").join(pid.to_string());
        let ends = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            std::fs::remove_dir_all(gone).unwrap();
        });
        assert_eq!(a.run(pid, "GC.run", SOON).unwrap_err(), "the JVM ended");
        ends.join().unwrap();
        c.kill().unwrap();
        c.wait().unwrap();
        // A pid that no process has any more.
        says(d.path(), pid, "4");
        let e = a.run(pid, "GC.run", SOON).unwrap_err();
        assert!(e.contains("signal the JVM"), "{e}");
        // A socket that nobody serves, and one whose JVM is too busy.
        let l = UnixListener::bind(d.path().join(".java_pid1")).unwrap();
        let e = a.run(1, "GC.run", Duration::from_millis(50)).unwrap_err();
        assert!(e.contains("GC.run still ran after 0 s"), "{e}");
        drop(l);
        // A program that another test started just now may hold it a moment longer.
        let t = Instant::now();
        while UnixStream::connect(d.path().join(".java_pid1")).is_ok() {
            assert!(t.elapsed() < Duration::from_secs(10), "somebody listens");
            std::thread::sleep(Duration::from_millis(1));
        }
        let e = a.run(1, "GC.run", SOON).unwrap_err();
        assert!(e.starts_with("connect "), "{e}");
        // No directory to ask in.
        let nowhere = Attach {
            tmp: d.path().join("none"),
            ..a
        };
        let e = nowhere.run(pid, "GC.run", SOON).unwrap_err();
        assert!(e.starts_with("create "), "{e}");
    }

    #[test]
    fn asks_where_a_jvm_listens() {
        let a = Attach::default();
        assert_eq!((a.tmp, a.proc), ("/tmp".into(), "/proc".into()));
        assert!(!catches("Name: java\n", 3) && !catches("SigCgt:\tx\n", 3));
    }
}
