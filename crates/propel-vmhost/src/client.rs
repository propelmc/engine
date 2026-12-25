//! The other side of a VM host: starts one as a child process and talks to it ([`crate::wire`]).
//!
//! A [`Host`] owns its process: dropped, it is killed and reaped, and the VM is gone with it.
//!
//! Answers have no names, only their order. So a host that owes one (whoever asked gave up) is asked
//! nothing more: its next answer would be taken for another question's. Nobody waits longer than they
//! want to, whether the host is busy with somebody else's question, takes nothing or doesn't answer.

use crate::wire::{Backend, Reply, Request, Spec};
use crate::{lock, ready, wait_while};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Somebody who waits, `since` when they began.
#[derive(Clone, Copy)]
struct Wait<'a> {
    since: Instant,
    p: Patience<'a>,
}

impl Wait<'_> {
    fn new(p: Patience<'_>) -> Wait<'_> {
        Wait {
            since: Instant::now(),
            p,
        }
    }

    /// Whether to wait on.
    fn lasts(&self) -> bool {
        self.since.elapsed() <= self.p.most && (self.p.wanted)()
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
    /// Its guest was stopped, for good.
    paused: AtomicBool,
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
            loop {
                // SAFETY: waitid on this process's own child, writing one siginfo_t.
                let (r, i) = unsafe {
                    let mut i: libc::siginfo_t = std::mem::zeroed();
                    let r = libc::waitid(libc::P_PID, pid, &raw mut i, libc::WEXITED | libc::WNOWAIT);
                    (r, i)
                };
                if r == 0 && i.si_code == libc::CLD_STOPPED {
                    // It is only stopped (`kill -STOP`, a debugger). Nobody asked, but macOS says so again
                    // and again until it goes on.
                    std::thread::sleep(LOOK);
                } else if r == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break;
                }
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
        // SAFETY: an open pipe, whose other end isn't changed by this.
        unsafe {
            let flags = libc::fcntl(say.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(say.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let mut h = Host {
            pid,
            talk: Mutex::new(Talk {
                say,
                hear: BufReader::new(hear),
                owes: false,
            }),
            ended,
            paused: AtomicBool::new(false),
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
    fn talk(&self, w: Wait<'_>) -> Result<MutexGuard<'_, Talk>, Error> {
        loop {
            match self.talk.try_lock() {
                Ok(t) => return Ok(t),
                Err(TryLockError::Poisoned(t)) => return Ok(t.into_inner()),
                Err(TryLockError::WouldBlock) if w.lasts() => std::thread::sleep(LOOK / 10),
                Err(TryLockError::WouldBlock) => return Err(Error::GaveUp),
            }
        }
    }

    /// Says all of `line`, as fast as the host takes it. The inner error is the pipe's: a host that ended
    /// meanwhile takes nothing (EPIPE), but what it said last still counts.
    fn say(&self, to: &mut ChildStdin, line: &str, w: Wait<'_>) -> Result<io::Result<()>, Error> {
        let line = format!("{line}\n");
        let mut left = line.as_bytes();
        while !left.is_empty() {
            match to.write(left) {
                Ok(n) => left = &left[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if self.ended().is_some() {
                        return Ok(Err(e));
                    }
                    if !w.lasts() {
                        return Err(Error::GaveUp);
                    }
                    ready(to.as_raw_fd(), libc::POLLOUT, LOOK);
                }
                Err(e) => return Ok(Err(e)),
            }
        }
        Ok(Ok(()))
    }

    fn exchange(&self, line: &str, p: Patience<'_>) -> Result<Reply, Error> {
        let w = Wait::new(p);
        self.exchange_in(&mut *self.talk(w)?, line, w)
    }

    /// Asks in conversation `t`.
    fn exchange_in(&self, t: &mut Talk, line: &str, w: Wait<'_>) -> Result<Reply, Error> {
        let Talk { say, hear, owes } = t;
        if std::mem::replace(owes, true) {
            return Err(self.ended().map_or(Error::GaveUp, |s| Error::Ended(Some(s))));
        }
        let said = self.say(say, line, w)?;
        while hear.buffer().is_empty() {
            // Not only the end of its output tells that it ended: another process may have got a copy.
            let ended = self.ended();
            if ready(hear.get_ref().as_raw_fd(), libc::POLLIN, LOOK) {
                break;
            }
            if ended.is_some() {
                return Err(Error::Ended(ended));
            }
            if !w.lasts() {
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
            Reply::Paused => {
                self.paused.store(true, Ordering::SeqCst);
                Ok(())
            }
            r => Err(unexpected(&r)),
        }
    }

    /// Lets the guest reach `backends` and nobody else ([`Request::Backends`]). A paused one reaches
    /// nobody any more, so its host isn't asked: a snapshot of it may take a while.
    pub fn link(&self, backends: Vec<Backend>, p: Patience<'_>) -> Result<(), Error> {
        let line = serde_json::to_string(&Request::Backends(backends)).map_err(io::Error::other)?;
        let w = Wait::new(p);
        let paused = || self.paused.load(Ordering::SeqCst);
        let until_paused = Patience {
            most: p.most,
            wanted: &|| !paused() && (p.wanted)(),
        };
        let t = self.talk(Wait { p: until_paused, ..w });
        if paused() {
            return Ok(());
        }
        match self.exchange_in(&mut *t?, &line, w)? {
            Reply::Linked => Ok(()),
            r => Err(unexpected(&r)),
        }
    }

    /// Its CPUs give way to nothing any more ([`Request::Hurry`]). One that is busy with somebody else's
    /// question for longer than `busy` isn't asked. Once it was, its answer is waited for as any other: whoever
    /// gave up on it would leave a host that can't be asked anything more.
    pub fn hurry(&self, busy: Duration, p: Patience<'_>) -> Result<(), Error> {
        let line = serde_json::to_string(&Request::Hurry).map_err(io::Error::other)?;
        let mut t = self.talk(Wait::new(Patience { most: busy, ..p }))?;
        match self.exchange_in(&mut t, &line, Wait::new(p))? {
            Reply::Hurried => Ok(()),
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
            behind: false,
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
            until_busy(&h);
            let t = Instant::now();
            assert!(matches!(h.pause(Patience { most, ..YES }), Err(Error::GaveUp)));
            assert!(t.elapsed() < Duration::from_secs(1));
            h.kill();
            assert!(matches!(first.join().unwrap(), Err(Error::Ended(Some(_)))));
        });
    }

    /// Waits until somebody else has asked `h` something.
    fn until_busy(h: &Host) {
        let end = Instant::now() + YES.most;
        while h.talk.try_lock().is_ok() {
            assert!(Instant::now() < end, "nobody asks");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn backends(n: usize) -> Vec<Backend> {
        let b = Backend {
            at: "172.16.1.1:25565".parse().unwrap(),
            vsock: "../b/v.sock".into(),
        };
        vec![b; n]
    }

    #[test]
    fn a_host_is_told_whom_its_guest_reaches_until_it_is_paused() {
        let h = host(
            r#"read s; echo '{"ready":{"ports":[]}}'
            read b; case $b in '{"backends":[{"at":"172.16.1.1:25565","vsock":"../b/v.sock"}]}') ;; *) exit 9;; esac
            echo '"linked"'; read b; echo '"paused"'; read p; echo '"paused"'; read s; exec sleep 60"#,
        )
        .unwrap();
        h.link(backends(1), YES).unwrap();
        let e = h.link(backends(0), YES).unwrap_err().to_string();
        assert!(e.contains("another question: Paused"), "{e}");
        h.pause(YES).unwrap();
        std::thread::scope(|s| {
            // Busy with a snapshot, for as long as that takes: nobody waits to tell it.
            let snap = s.spawn(|| h.snapshot("a".into(), "b".into(), YES));
            until_busy(&h);
            let t = Instant::now();
            h.link(backends(1), YES).unwrap();
            assert!(t.elapsed() < Duration::from_secs(1));
            h.kill();
            assert!(snap.join().unwrap().is_err());
        });
    }

    #[test]
    fn a_host_is_told_that_somebody_waits() {
        let h = host(
            r#"read s; echo '{"ready":{"ports":[]}}'; read b; [ "$b" = '"hurry"' ] || exit 9
            echo '"hurried"'; read b; echo '"paused"'; read s; exec sleep 60"#,
        )
        .unwrap();
        h.hurry(YES.most, YES).unwrap();
        let e = h.hurry(YES.most, YES).unwrap_err().to_string();
        assert!(e.contains("another question: Paused"), "{e}");
        h.kill();
        assert!(matches!(h.hurry(YES.most, YES), Err(Error::Ended(_))));
    }

    /// One that wouldn't be waited for couldn't be asked anything any more, and its VM would be lost.
    #[test]
    fn who_told_a_slow_host_waits_for_it_but_not_for_its_turn() {
        let h = host(
            r#"read s; echo '{"ready":{"ports":[]}}'; read b; sleep 0.3; echo '"hurried"'
            read p; echo '"paused"'; read s; exec sleep 60"#,
        )
        .unwrap();
        let soon = Duration::from_millis(50);
        h.hurry(soon, YES).unwrap();
        h.pause(YES).unwrap();
        std::thread::scope(|s| {
            let snap = s.spawn(|| h.snapshot("a".into(), "b".into(), YES));
            until_busy(&h);
            assert!(matches!(h.hurry(soon, YES), Err(Error::GaveUp)));
            h.kill();
            assert!(
                matches!(snap.join().unwrap(), Err(Error::Ended(_))),
                "it was asked as before"
            );
        });
    }

    #[test]
    fn a_host_that_takes_nothing_is_given_up() {
        // It reads slowly at first, but all of it: more than a pipe holds.
        let h = host(
            r#"read s; echo '{"ready":{"ports":[]}}'; sleep 0.2; read b; echo '"linked"'; exec sleep 60"#,
        )
        .unwrap();
        h.link(backends(5000), YES).unwrap();
        // Now nothing at all.
        let most = Duration::from_millis(100);
        let t = Instant::now();
        let e = h.link(backends(5000), Patience { most, ..YES });
        assert!(matches!(e, Err(Error::GaveUp)), "{e:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
        // One that ends instead is seen to.
        let h = host(r#"read s; echo '{"ready":{"ports":[]}}'; sleep 0.2; exit 3"#).unwrap();
        let e = h.link(backends(5000), YES);
        assert!(
            matches!(&e, Err(Error::Ended(Some(s))) if s.code() == Some(3)),
            "{e:?}"
        );
    }

    #[test]
    fn a_host_that_is_stopped_hangs_nobody() {
        let h = host(r#"read s; echo '{"ready":{"ports":[]}}'; exec sleep 60"#).unwrap();
        let signal = |s| {
            // SAFETY: the child above, which isn't reaped before `h` goes.
            assert_eq!(unsafe { libc::kill(h.pid().cast_signed(), s) }, 0);
            std::thread::sleep(Duration::from_millis(100));
        };
        signal(libc::SIGSTOP);
        assert!(h.ended().is_none());
        signal(libc::SIGCONT);
        assert!(h.ended().is_none());
        signal(libc::SIGSTOP);
        let most = Duration::from_millis(100);
        let e = h.link(vec![], Patience { most, ..YES });
        assert!(matches!(e, Err(Error::GaveUp)), "{e:?}");
        assert_eq!(h.kill().unwrap().signal(), Some(libc::SIGKILL));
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
