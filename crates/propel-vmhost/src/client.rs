//! The other side of a VM host: starts one as a child process and talks to it ([`crate::wire`]).
//!
//! A [`Host`] owns its process: dropped, it is killed and reaped, and the VM is gone with it.
//!
//! Answers have no names, only their order. So a host that owes one (whoever asked gave up) is asked
//! nothing more: its next answer would be taken for another question's.

use crate::wire::{Reply, Request, Spec};
use crate::{lock, ready, wait_while};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

/// How often a wait looks whether it is still wanted.
const LOOK: Duration = Duration::from_millis(20);

/// Why there is no answer.
#[derive(Debug)]
pub enum Error {
    /// The host says what went wrong.
    Failed(String),
    /// The host ended instead; how, if it is known.
    Ended(Option<ExitStatus>),
    /// It took too long, or isn't wanted any more; or there was no answer to an earlier question.
    GaveUp,
    Io(io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Failed(e) => write!(f, "the VM host: {e}"),
            Error::Ended(Some(s)) => write!(f, "the VM host ended ({s})"),
            Error::Ended(None) => write!(f, "the VM host ended"),
            Error::GaveUp => write!(f, "the VM host didn't answer in time"),
            Error::Io(e) => write!(f, "talking to the VM host failed: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

/// How long to wait for an answer: up to `most`, as long as `wanted` says so.
#[derive(Clone, Copy)]
pub struct Patience<'a> {
    pub most: Duration,
    pub wanted: &'a dyn Fn() -> bool,
}

impl std::fmt::Debug for Patience<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Patience({:?})", self.most)
    }
}

impl Patience<'_> {
    /// Whether to wait on, `since` when it began.
    fn lasts(&self, since: Instant) -> bool {
        since.elapsed() <= self.most && (self.wanted)()
    }
}

/// Both ends of the conversation.
#[derive(Debug)]
struct Talk {
    say: ChildStdin,
    hear: BufReader<ChildStdout>,
    /// It was asked something and hasn't answered.
    owes: bool,
}

type Ended = Arc<(Mutex<Option<ExitStatus>>, Condvar)>;

/// A running VM host.
#[derive(Debug)]
pub struct Host {
    pid: u32,
    talk: Mutex<Talk>,
    ended: Ended,
    /// Where this machine reaches each of the guest's ports ([`Spec::ports`]).
    pub ports: Vec<SocketAddr>,
}

impl Host {
    /// Starts the program `c` as a VM's host (its working directory and standard error are the caller's
    /// to set) and returns once the VM runs. `gone` is called when it has ended, however it did.
    pub fn start(
        mut c: Command,
        spec: &Spec,
        p: Patience<'_>,
        gone: impl FnOnce() + Send + 'static,
    ) -> Result<Host, Error> {
        c.args([crate::COMMAND, &std::process::id().to_string()]);
        // Its own process group: a Ctrl-C meant for its parent doesn't end it first.
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).process_group(0);
        let mut child = c.spawn()?;
        let pid = child.id();
        let (Some(say), Some(hear)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other("a child without pipes").into());
        };
        let ended = Ended::default();
        let tell = ended.clone();
        let reap = move || {
            // Seen first and reaped under the lock, so that nobody kills a pid that is reused.
            // SAFETY: waitid on this process's own child, writing one siginfo_t.
            unsafe {
                let mut i: libc::siginfo_t = std::mem::zeroed();
                while libc::waitid(libc::P_PID, pid, &raw mut i, libc::WEXITED | libc::WNOWAIT) != 0
                    && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                {}
            }
            let mut g = lock(&tell.0);
            *g = Some(child.wait().unwrap_or_default());
            tell.1.notify_all();
            drop(g);
            gone();
        };
        if let Err(e) = crate::small_thread("vm-end", reap) {
            // SAFETY: this process's own child, which nobody else reaps.
            unsafe {
                libc::kill(pid.cast_signed(), libc::SIGKILL);
                libc::waitpid(pid.cast_signed(), std::ptr::null_mut(), 0);
            }
            return Err(e.into());
        }
        let mut h = Host {
            pid,
            talk: Mutex::new(Talk {
                say,
                hear: BufReader::new(hear),
                owes: false,
            }),
            ended,
            ports: Vec::new(),
        };
        match h.exchange(&serde_json::to_string(spec).map_err(io::Error::other)?, p)? {
            Reply::Ready { ports } => {
                h.ports = ports
                    .into_iter()
                    .map(|p| SocketAddr::from((Ipv4Addr::LOCALHOST, p)))
                    .collect();
                Ok(h)
            }
            r => Err(unexpected(&r)),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The conversation, once whoever has it is done.
    fn talk(&self, since: Instant, p: Patience<'_>) -> Result<MutexGuard<'_, Talk>, Error> {
        loop {
            match self.talk.try_lock() {
                Ok(t) => return Ok(t),
                Err(TryLockError::Poisoned(t)) => return Ok(t.into_inner()),
                Err(TryLockError::WouldBlock) if p.lasts(since) => std::thread::sleep(LOOK / 10),
                Err(TryLockError::WouldBlock) => return Err(Error::GaveUp),
            }
        }
    }

    fn exchange(&self, line: &str, p: Patience<'_>) -> Result<Reply, Error> {
        let since = Instant::now();
        let mut t = self.talk(since, p)?;
        let Talk { say, hear, owes } = &mut *t;
        if std::mem::replace(owes, true) {
            return Err(self.ended().map_or(Error::GaveUp, |s| Error::Ended(Some(s))));
        }
        // A host that ended meanwhile takes nothing (EPIPE); what it said last still counts.
        let said = say
            .write_all(format!("{line}\n").as_bytes())
            .and_then(|()| say.flush());
        while hear.buffer().is_empty() {
            // Not only the end of its output tells that it ended: another process may have got a copy.
            let ended = self.ended();
            if ready(hear.get_ref().as_raw_fd(), libc::POLLIN, LOOK) {
                break;
            }
            if ended.is_some() {
                return Err(Error::Ended(ended));
            }
            if !p.lasts(since) {
                return Err(Error::GaveUp);
            }
        }
        let mut answer = String::new();
        hear.read_line(&mut answer)?;
        if answer.is_empty() {
            let how = self.wait(Some(Duration::from_secs(1)));
            return Err(match said {
                Err(e) if how.is_none() => Error::Io(e),
                _ => Error::Ended(how),
            });
        }
        let answer = serde_json::from_str(&answer).map_err(io::Error::other)?;
        *owes = false;
        match answer {
            Reply::Failed(e) => Err(Error::Failed(e)),
            r => Ok(r),
        }
    }

    /// Asks for `r` and waits for the answer.
    pub fn ask(&self, r: &Request, p: Patience<'_>) -> Result<Reply, Error> {
        self.exchange(&serde_json::to_string(r).map_err(io::Error::other)?, p)
    }

    /// Stops the guest for good.
    pub fn pause(&self, p: Patience<'_>) -> Result<(), Error> {
        match self.ask(&Request::Pause, p)? {
            Reply::Paused => Ok(()),
            r => Err(unexpected(&r)),
        }
    }

    /// Writes the paused guest to two files ([`Request::Snapshot`]); how many bytes of memory it had to
    /// keep.
    pub fn snapshot(
        &self,
        vmstate: std::path::PathBuf,
        mem: std::path::PathBuf,
        p: Patience<'_>,
    ) -> Result<u64, Error> {
        match self.ask(&Request::Snapshot { vmstate, mem }, p)? {
            Reply::Saved { bytes } => Ok(bytes),
            r => Err(unexpected(&r)),
        }
    }

    /// How it ended, if it did.
    pub fn ended(&self) -> Option<ExitStatus> {
        *lock(&self.ended.0)
    }

    /// Waits until it ended, or for `most`.
    pub fn wait(&self, most: Option<Duration>) -> Option<ExitStatus> {
        let (how, changed) = &*self.ended;
        let most = most.unwrap_or(Duration::MAX);
        *wait_while(changed, lock(how), most, |s| s.is_none())
    }

    /// Kills it, and returns once it is gone.
    pub fn kill(&self) -> Option<ExitStatus> {
        {
            let g = lock(&self.ended.0);
            if g.is_none() {
                // SAFETY: the child isn't reaped yet (that takes the lock), so the pid is its own.
                unsafe { libc::kill(self.pid.cast_signed(), libc::SIGKILL) };
            }
        }
        self.wait(None)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.kill();
    }
}

fn unexpected(r: &Reply) -> Error {
    Error::Failed(format!("an answer to another question: {r:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Start;
    use std::os::unix::process::ExitStatusExt;

    const YES: Patience<'static> = Patience {
        most: Duration::from_secs(10),
        wanted: &|| true,
    };

    fn spec() -> Spec {
        Spec {
            start: Start::Restore {
                vmstate: "v".into(),
                mem: "m".into(),
            },
            disks: vec![],
            ports: vec![1, 2],
            egress: false,
        }
    }

    /// A shell script, given what the program would be as `$0` and `$1`.
    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]).stderr(Stdio::null());
        c
    }

    /// A host played by a shell script.
    fn host(script: &str) -> Result<Host, Error> {
        Host::start(sh(script), &spec(), YES, || ())
    }

    #[test]
    fn a_host_is_asked_and_answers() {
        let h = host(
            r#"[ "$0 $1" = "vm-host $PPID" ] || exit 8
            read spec; case $spec in *'"mem":"m"'*) ;; *) exit 9;; esac
            echo '{"ready":{"ports":[7,8]}}'; read p; echo "\"paused\""
            read s; echo '{"saved":{"bytes":5}}'; read s; echo '{"failed":"disk full"}'
            read p; echo '{"saved":{"bytes":1}}'; read p; exit 4"#,
        )
        .unwrap();
        let ports: Vec<String> = h.ports.iter().map(ToString::to_string).collect();
        assert_eq!(ports, ["127.0.0.1:7", "127.0.0.1:8"]);
        assert!(h.pid() > 0 && h.ended().is_none());
        assert!(h.wait(Some(Duration::from_millis(1))).is_none());
        h.pause(YES).unwrap();
        let snap = || h.snapshot("a".into(), "b".into(), YES);
        assert_eq!(snap().unwrap(), 5);
        assert_eq!(snap().unwrap_err().to_string(), "the VM host: disk full");
        let e = h.pause(YES).unwrap_err().to_string();
        assert!(e.contains("another question: Saved"), "{e}");
        let e = snap().unwrap_err().to_string();
        assert!(e.contains("ended (exit status: 4)"), "{e}");
        assert_eq!(h.ended().unwrap().code(), Some(4));
        assert_eq!(h.kill().unwrap().code(), Some(4));
        // Asked after its end.
        assert!(matches!(h.pause(YES), Err(Error::Ended(Some(_)))));
    }

    #[test]
    fn a_host_that_does_not_start_says_why() {
        let e = host(r#"read s; echo '{"failed":"no kernel"}'; exit 1"#).unwrap_err();
        assert!(matches!(&e, Error::Failed(m) if m == "no kernel"), "{e}");
        assert!(matches!(host("exit 3"), Err(Error::Ended(Some(s))) if s.code() == Some(3)));
        assert!(matches!(host("read s; echo hello"), Err(Error::Io(_))));
        assert!(matches!(
            host(r#"read s; echo '"paused"'"#),
            Err(Error::Failed(_))
        ));
        let c = Command::new("/nonexistent/host");
        let e = Host::start(c, &spec(), YES, || ()).unwrap_err();
        assert!(e.to_string().contains("failed: "), "{e}");
        assert_eq!(Error::Ended(None).to_string(), "the VM host ended");
    }

    #[test]
    fn its_end_is_told_once_it_can_be_seen() {
        let (tell, told) = std::sync::mpsc::channel();
        let c = sh(r#"read s; echo '{"ready":{"ports":[]}}'; read a; exit 3"#);
        let h = Host::start(c, &spec(), YES, move || tell.send(()).unwrap()).unwrap();
        assert!(told.try_recv().is_err() && h.ended().is_none());
        assert!(h.pause(YES).is_err());
        told.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(h.ended().unwrap().code(), Some(3));
    }

    #[test]
    fn nobody_waits_for_ever() {
        let start = |p| Host::start(sh("read s; exec sleep 60"), &spec(), p, || ()).unwrap_err();
        let t = Instant::now();
        let most = Duration::from_millis(50);
        assert!(matches!(start(Patience { most, ..YES }), Error::GaveUp));
        let e = start(Patience {
            wanted: &|| false,
            ..YES
        });
        assert_eq!(e.to_string(), "the VM host didn't answer in time");
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(format!("{YES:?}").contains("10s"));
    }

    #[test]
    fn a_late_answer_is_nobodys() {
        let h = host(
            r#"read s; echo '{"ready":{"ports":[]}}'; read a; sleep 0.3; echo '{"saved":{"bytes":1}}'
            read b; echo '{"failed":"disk full"}'; exec sleep 60"#,
        )
        .unwrap();
        let most = Duration::from_millis(50);
        let e = h.snapshot("a".into(), "b".into(), Patience { most, ..YES });
        assert!(matches!(e, Err(Error::GaveUp)), "{e:?}");
        std::thread::sleep(Duration::from_millis(400));
        let e = h.snapshot("c".into(), "d".into(), YES);
        assert!(matches!(e, Err(Error::GaveUp)), "{e:?}");
        // Whoever waits for somebody else's answer has their own patience.
        let h = host(r#"read s; echo '{"ready":{"ports":[]}}'; exec sleep 60"#).unwrap();
        std::thread::scope(|s| {
            let first = s.spawn(|| h.pause(YES));
            std::thread::sleep(Duration::from_millis(100));
            let t = Instant::now();
            assert!(matches!(h.pause(Patience { most, ..YES }), Err(Error::GaveUp)));
            assert!(t.elapsed() < Duration::from_secs(1));
            h.kill();
            assert!(matches!(first.join().unwrap(), Err(Error::Ended(Some(_)))));
        });
    }

    #[test]
    fn a_host_that_ended_is_not_waited_for() {
        // Something it started still has its output, which so doesn't end with it.
        let h = host(r#"read s; echo '{"ready":{"ports":[]}}'; sleep 5 & read s; exit 3"#).unwrap();
        let t = Instant::now();
        let e = h.pause(YES);
        assert!(
            matches!(&e, Err(Error::Ended(Some(s))) if s.code() == Some(3)),
            "{e:?}"
        );
        assert!(t.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn a_dropped_host_is_gone() {
        let h = host(r#"read s; echo '{"ready":{"ports":[]}}'; exec sleep 60"#).unwrap();
        let ended = h.ended.clone();
        drop(h);
        assert_eq!(lock(&ended.0).unwrap().signal(), Some(libc::SIGKILL));
    }
}
