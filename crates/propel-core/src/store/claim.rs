//! The locks one running daemon (`propel-engine serve`) holds for its lifetime, so that its run directory,
//! and on macOS its home, are its alone: a daemon ends what it finds running there as an earlier one's.
//!
//! On Linux there is one daemon to a host, systemd's: its VMs' cgroups and networks and its huge pages are the
//! host's, and a daemon ends, removes and resizes what it finds there too. So one that was given other
//! directories also takes the lock of the usual run directory ([`super::RUN_DIR`], [`Store::claim_host`]), and
//! before it does anything else. On a Mac a daemon is started for each home a command names, in a run directory
//! that may be named too (`PROPEL_RUN_DIR`), so it takes both. Either says in them who it is: another command
//! can tell one that is ending, whose place it is to take, from one that goes on elsewhere.

use super::Store;
use crate::fsx::{FileLock, real_path};
use crate::{PropelError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LOCK: &str = "daemon.lock";
/// How long a daemon that starts tries for its directories ([`Store::claim`]): a command that looks whether
/// one runs has them for a moment.
pub const CLAIM_WAIT: Duration = Duration::from_secs(1);
/// How often a lock that is held is tried again: a command waits for it.
const POLL: Duration = Duration::from_millis(5);

/// Who has the locks, as it says in them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Daemon {
    pub home: PathBuf,
    pub run: PathBuf,
    /// Where it listens, or is about to.
    pub socket: PathBuf,
    pid: u32,
    /// When that process began ([`began`]): by the time it is read, the pid may be another's.
    began: Option<u64>,
}

impl Daemon {
    /// Process `pid`, the daemon of `store` that listens at `socket`.
    pub fn new(pid: u32, store: &Store, socket: &Path) -> Daemon {
        // Whoever reads it is in another directory.
        let whole = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        Daemon {
            home: whole(&store.home),
            run: whole(&store.run),
            socket: whole(socket),
            pid,
            began: began(pid),
        }
    }
}

/// When process `pid` of this user's began, in microseconds; `None` where there is no telling, and that is
/// everywhere but on a Mac, where alone a daemon is ended by its pid.
#[cfg(target_os = "macos")]
fn began(pid: u32) -> Option<u64> {
    let mut i = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: a live buffer of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid.cast_signed(),
            libc::PROC_PIDTBSDINFO,
            0,
            i.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: filled by the call above; any bytes are one.
    let i = unsafe { i.assume_init() };
    Some(i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec)
}
#[cfg(not(target_os = "macos"))]
fn began(_: u32) -> Option<u64> {
    None
}

/// Tries the lock at `path`. Whoever gets it wipes what the last one said there: the next that has it may
/// not have said anything yet.
fn try_lock(path: &Path) -> Result<Option<FileLock>> {
    let mut l = crate::fsx::try_lock_file(path)?;
    if let Some(l) = &mut l {
        let _ = l.note("");
    }
    Ok(l)
}

/// A daemon's hold on its directories; released on drop, at once.
#[derive(Debug)]
pub struct DaemonLock(Vec<FileLock>);

impl DaemonLock {
    /// Says whose it is. Best effort: without it only a refusal is vaguer.
    pub fn sign(&mut self, by: &Daemon) {
        let text = serde_json::to_string(by).unwrap_or_default();
        for l in &mut self.0 {
            let _ = l.note(&text);
        }
    }
}

/// A lock another process has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    lock: PathBuf,
    /// Who that is, if it is a daemon that has got as far as saying so.
    pub daemon: Option<Daemon>,
}

impl Holder {
    fn of(lock: &Path) -> Holder {
        Holder {
            lock: lock.to_path_buf(),
            daemon: std::fs::read(lock)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok()),
        }
    }

    /// Whether it listens at another socket than `sock`: it goes on there, and isn't about to end.
    pub fn serves_elsewhere(&self, sock: &Path) -> bool {
        #[cfg(unix)]
        let listens = |at: &Path| std::os::unix::net::UnixStream::connect(at).is_ok();
        #[cfg(not(unix))]
        let listens = |_: &Path| false;
        self.daemon
            .as_ref()
            .is_some_and(|d| real_path(&d.socket) != real_path(sock) && listens(&d.socket))
    }

    /// Its process, if it said which that is and it is still there. (Always `None` but on a Mac.)
    pub fn pid(&self) -> Option<u32> {
        let d = self.daemon.as_ref()?;
        (d.began.is_some() && began(d.pid) == d.began).then_some(d.pid)
    }

    /// The refusal (`in_use`) of whoever needs the lock; `more`: what else there is to say of its holder.
    pub fn in_use(&self, more: Option<&str>) -> PropelError {
        let who = match &self.daemon {
            Some(d) => format!(
                "the daemon of {} that listens on {}{}",
                d.home.display(),
                d.socket.display(),
                self.pid().map_or(String::new(), |pid| format!(" (pid {pid})"))
            ),
            None if cfg!(target_os = "macos") => "another `propel-engine serve`".to_owned(),
            None => "another `propel-engine serve` (systemctl status propel)".to_owned(),
        };
        PropelError::InUse {
            kind: "daemon".into(),
            id: crate::fsx::parent_dir(&self.lock).display().to_string(),
            dependents: vec![match more {
                Some(more) => format!("{who}, {more}"),
                None => who,
            }],
        }
    }
}

impl Store {
    /// The locks of this store's daemon.
    fn daemon_locks(&self) -> Vec<PathBuf> {
        let mut dirs = vec![&self.run];
        // First: it is the one a daemon that was started with another run directory has as well.
        if cfg!(target_os = "macos") && self.home != self.run {
            dirs.insert(0, &self.home);
        }
        dirs.into_iter().map(|d| d.join(LOCK)).collect()
    }

    /// Takes this store's directories for a daemon, unless another has one of them: that one.
    pub fn try_claim(&self) -> Result<std::result::Result<DaemonLock, Holder>> {
        self.try_hold(None)
    }

    /// [`Store::try_claim`], and the lock in `host`.
    fn try_hold(&self, host: Option<&Path>) -> Result<std::result::Result<DaemonLock, Holder>> {
        let make = || {
            self.make_dirs()?;
            let Some(dir) = host else { return Ok(()) };
            crate::fsx::past_an_uninstall(|| {
                std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))
            })
        };
        make()?;
        let mut paths = self.daemon_locks();
        // Compared now that they are there.
        paths.extend(
            host.filter(|h| real_path(h) != real_path(&self.run))
                .map(|h| h.join(LOCK)),
        );
        let mut held = Vec::new();
        for path in paths {
            loop {
                match try_lock(&path)? {
                    Some(l) if l.is_at(&path) => {
                        held.push(l);
                        break;
                    }
                    // An uninstall has removed it since it was opened.
                    Some(_) => make()?,
                    None => return Ok(Err(Holder::of(&path))),
                }
            }
        }
        Ok(Ok(DaemonLock(held)))
    }

    /// [`Store::try_claim`], tried until `within` has passed: whoever holds them may be about to end, or
    /// have only looked whether anybody does. `Err` as [`Holder::in_use`] says it.
    pub fn claim(&self, within: Duration) -> Result<DaemonLock> {
        self.hold(None, within)
    }

    /// [`Store::claim`] for the one daemon of a host, whose lock is in `host`.
    pub fn claim_host(&self, host: &Path, within: Duration) -> Result<DaemonLock> {
        self.hold(Some(host), within)
    }

    fn hold(&self, host: Option<&Path>, within: Duration) -> Result<DaemonLock> {
        let t = Instant::now();
        loop {
            match self.try_hold(host)? {
                Ok(lock) => return Ok(lock),
                Err(h) if t.elapsed() >= within => return Err(h.in_use(None)),
                Err(_) => std::thread::sleep(POLL),
            }
        }
    }

    /// Who has the run directory, if anybody does. Asking makes none.
    pub fn holder(&self) -> Result<Option<Holder>> {
        let lock = self.run.join(LOCK);
        let free = !lock.is_file() || try_lock(&lock)?.is_some();
        Ok((!free).then(|| Holder::of(&lock)))
    }

    /// [`Store::holder`], if that is another home's daemon.
    pub fn run_dir_taken(&self) -> Result<Option<Holder>> {
        let others = |h: &Holder| {
            h.daemon
                .as_ref()
                .is_some_and(|d| real_path(&d.home) != real_path(&self.home))
        };
        Ok(self.holder()?.filter(others))
    }

    /// Gives them back at an uninstall: their files go, and the run directory if nothing else is in it.
    pub fn release_for_good(&self, held: DaemonLock) {
        for l in self.daemon_locks() {
            let _ = std::fs::remove_file(l);
        }
        let _ = std::fs::remove_dir(&self.run);
        drop(held);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(d: &Path, home: &str, run: &str) -> Store {
        Store::new(&d.join(home), &d.join(run))
    }

    #[cfg(unix)]
    fn daemon(s: &Store) -> Daemon {
        Daemon::new(std::process::id(), s, &s.run.join("propel.sock"))
    }

    /// (No daemon runs on Windows, where nobody can read a file that is locked.)
    #[cfg(unix)]
    #[test]
    fn one_daemon_has_a_run_directory_and_on_a_mac_a_home() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path(), "home", "run");
        assert_eq!(s.run_dir_taken().unwrap(), None, "no directory");
        assert!(!s.run.exists());
        let mut held = s.claim(Duration::ZERO).unwrap();
        let e = s.claim(Duration::ZERO).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
        assert!(e.to_string().contains("another `propel-engine serve`"), "{e}");
        held.sign(&daemon(&s));
        let h = s.try_claim().unwrap().unwrap_err();
        assert_eq!(h.daemon, Some(daemon(&s)));
        assert_eq!(s.run_dir_taken().unwrap(), None, "it is its own");

        let (same_run, same_home) = (store(d.path(), "other", "run"), store(d.path(), "home", "run2"));
        assert!(same_run.try_claim().unwrap().is_err());
        let taken = same_run.run_dir_taken().unwrap().unwrap();
        assert_eq!(taken.daemon, Some(daemon(&s)));
        assert_eq!(same_home.try_claim().unwrap().is_err(), cfg!(target_os = "macos"));
        let e = taken.in_use(Some("so there")).to_string();
        let who = daemon(&s);
        let pid = if cfg!(target_os = "macos") {
            format!(" (pid {})", std::process::id())
        } else {
            String::new()
        };
        for part in [
            who.home.to_str().unwrap(),
            who.socket.to_str().unwrap(),
            &format!("{pid}, so there"),
        ] {
            assert!(e.contains(part), "{e}");
        }
        // The home of one that holds its run directory only by a link to it.
        #[cfg(target_os = "macos")]
        {
            std::os::unix::fs::symlink(&s.home, d.path().join("link")).unwrap();
            assert_eq!(store(d.path(), "link", "run").run_dir_taken().unwrap(), None);
        }
        drop(held);
        let lock = s.run.join(LOCK);
        assert!(std::fs::metadata(&lock).unwrap().len() > 0);
        assert_eq!(same_run.run_dir_taken().unwrap(), None, "nobody has it now");
        // What the last one said isn't taken for the next one's, which has said nothing yet.
        assert_eq!(std::fs::metadata(&lock).unwrap().len(), 0);
        let _next = same_run.try_claim().unwrap().unwrap();
        assert_eq!(s.holder().unwrap().unwrap().daemon, None);
    }

    /// Two that share no directory, but the host.
    #[cfg(unix)]
    #[test]
    fn one_daemon_has_a_host_wherever_its_directories_are() {
        let d = tempfile::tempdir().unwrap();
        let (usual, other) = (store(d.path(), "home", "run"), store(d.path(), "home2", "run2"));
        let claim = |s: &Store| s.claim_host(&usual.run, Duration::ZERO);
        // The usual one has a single lock for both.
        let mut held = claim(&usual).unwrap();
        held.sign(&daemon(&usual));
        let e = claim(&other).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
        assert!(
            e.to_string().contains(daemon(&usual).home.to_str().unwrap()),
            "{e}"
        );
        drop(held);
        let mut held = claim(&other).unwrap();
        held.sign(&daemon(&other));
        // Whoever looks at the host's own directory learns whose it is.
        let h = usual.holder().unwrap().unwrap();
        assert_eq!(h.daemon.unwrap().run, daemon(&other).run);
        assert!(claim(&usual).is_err() && claim(&store(d.path(), "home3", "run3")).is_err());
        assert!(claim(&other).is_err());
    }

    /// It is told by where it listens, however that is written, and by a process that is still the same.
    #[cfg(unix)]
    #[test]
    fn a_holder_is_known_by_its_place_and_its_process() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path(), "home", "run");
        let mut held = s.claim(Duration::ZERO).unwrap();
        let _listens = std::os::unix::net::UnixListener::bind(s.run.join("propel.sock")).unwrap();
        held.sign(&daemon(&s));
        std::os::unix::fs::symlink(d.path(), d.path().join("link")).unwrap();
        let linked = d.path().join("link/run");
        let h = s.holder().unwrap().unwrap();
        assert!(!h.serves_elsewhere(&linked.join("propel.sock")));
        assert!(h.serves_elsewhere(&linked.join("other.sock")));
        let here = cfg!(target_os = "macos").then(std::process::id);
        assert_eq!(h.pid(), here);
        // A process that has the pid of one that is gone.
        let gone = Daemon {
            began: Some(1),
            ..daemon(&s)
        };
        held.sign(&gone);
        let h = s.holder().unwrap().unwrap();
        assert_eq!((h.pid(), h.daemon), (None, Some(gone)));
        // A daemon is told where to listen in its own directory's terms.
        let here = Store::new(Path::new("home"), Path::new("run"));
        let d = Daemon::new(1, &here, Path::new("x.sock"));
        assert!(d.home.is_absolute() && d.run.is_absolute() && d.socket.is_absolute());
    }

    #[test]
    fn a_claim_waits_for_one_that_ends_and_outlives_an_uninstall() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path(), "home", "run");
        let held = s.claim(Duration::ZERO).unwrap();
        std::thread::scope(|t| {
            let next = t.spawn(|| s.claim(Duration::from_secs(20)));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!next.is_finished());
            // The files are gone with it: whoever waited has new ones, which exclude the next.
            s.release_for_good(held);
            let _next = next.join().unwrap().unwrap();
            assert!(s.try_claim().unwrap().is_err());
        });
        // One directory for both.
        let one = store(d.path(), "one", "one");
        let _held = one.claim(Duration::ZERO).unwrap();
        assert!(one.try_claim().unwrap().is_err());
    }
}
