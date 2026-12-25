//! Per-instance cgroup v2 placement (spec §3.2), optional: without a writable cgroup2 hierarchy
//! Propel degrades to PDEATHSIG + PID tracking.
//!
//! Instances live in `<root>/propel/instances/<id>`, the VM of a base that is being made in
//! `<root>/propel-bases/<id>`, behind everything else on the host ([`behind`]). Cleanup is `cgroup.kill`
//! (Linux ≥ 5.14), falling back to SIGKILL of every pid in `cgroup.procs`, then `rmdir` once the cgroup is
//! empty.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";
pub const BASE: &str = "propel/instances";
/// How often the limit of who writes is set anew ([`InstanceCgroup::slowed`]): a disk takes some 10 MiB in this time.
const RENEW: Duration = Duration::from_millis(50);
/// The background disk tiers' cgroup, beside the instances' ([`IdleCgroup`]).
pub const DISK: &str = "propel/disk";
/// Where the VMs of bases are ([`behind`]). `cpu.idle` only counts among siblings: beside the instances' it
/// would put them behind other VMs, and not behind whatever else the host does.
pub const BASES: &str = "propel-bases";

/// A cgroup whose processes only get CPU no other cgroup wants (`cpu.idle = 1`, Linux ≥ 5.15):
/// the daemon's background compression runs there, beside the instances' cgroups, and what makes a
/// base ([`BASES`]). `nice` and `SCHED_IDLE` only order threads within one cgroup — across sibling
/// cgroups the scheduler weighs the groups, so a reniced thread in the daemon's cgroup still takes
/// ~0.9 CPU from saturated VMs; one in an idle cgroup takes ~0.01.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleCgroup {
    pub path: PathBuf,
}

impl IdleCgroup {
    /// Makes `<root>/<name>` with `cpu.idle = 1`: the cpu controller enabled for the children of the root
    /// and of all in between, where it isn't. An `Err` (no cgroup2 mount, no cpu controller, a kernel
    /// without `cpu.idle`, no permission) means "renice instead".
    pub fn create(root: &Path, name: &str) -> io::Result<IdleCgroup> {
        if !root.join("cgroup.controllers").is_file() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is not a cgroup2 mount", root.display()),
            ));
        }
        let mut path = root.to_owned();
        for part in Path::new(name) {
            enable("cpu", &path)?;
            path.push(part);
            std::fs::create_dir_all(&path)?;
        }
        let idle = path.join("cpu.idle");
        if !idle.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is missing (Linux < 5.15)", idle.display()),
            ));
        }
        std::fs::write(&idle, "1")?;
        if std::fs::read_to_string(&idle)?.trim() != "1" {
            return Err(io::Error::other(format!("{} didn't take 1", idle.display())));
        }
        Ok(IdleCgroup { path })
    }

    /// Sets its `cpu.idle`: `false` gives its processes a normal cgroup's weight.
    pub fn set_idle(&self, idle: bool) -> io::Result<()> {
        std::fs::write(self.path.join("cpu.idle"), if idle { "1" } else { "0" })
    }

    /// Its `cgroup.procs`: a process that writes `0` to it moves itself in.
    pub fn procs_file(&self) -> PathBuf {
        self.path.join("cgroup.procs")
    }
}

/// Enables `controller` for `dir`'s children, unless it is already.
fn enable(controller: &str, dir: &Path) -> io::Result<()> {
    let ctl = dir.join("cgroup.subtree_control");
    let on = std::fs::read_to_string(&ctl)?;
    if on.split_whitespace().any(|c| c == controller) {
        return Ok(());
    }
    std::fs::write(&ctl, format!("+{controller}"))
}

/// Lets the kernel count the memory of each cgroup in `<root>/<of>`, a VM's, by itself: for what is read and set
/// there ([`InstanceCgroup::out_of_memory`], [`InstanceCgroup::slowed`], a sandbox's memory).
fn count_memory(root: &Path, of: &str) -> io::Result<()> {
    if !root.join("cgroup.controllers").is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let mut dir = root.to_owned();
    enable("memory", &dir)?;
    for part in Path::new(of) {
        dir.push(part);
        std::fs::create_dir_all(&dir)?;
        enable("memory", &dir)?;
    }
    Ok(())
}

/// Why the kernel doesn't count the memory of each instance's cgroup here, if it doesn't.
pub fn memory_uncounted(root: &Path) -> Option<String> {
    count_memory(root, BASE).err().map(|e| match e.kind() {
        // cgroup v2: one with processes in it can't share out its memory (but for the machine's own).
        io::ErrorKind::ResourceBusy => format!(
            "{} has processes in it, as a container's has; only one without any can share out its memory",
            root.display()
        ),
        io::ErrorKind::NotFound => format!("{} has no memory controller of cgroup v2", root.display()),
        _ => format!("{}: {e}", root.display()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceCgroup {
    pub path: PathBuf,
}

impl InstanceCgroup {
    /// Creates the instance cgroup. This is also the availability probe: an `Err` (no cgroup2
    /// mount at `root`, or no permission to create in it) means "run without one" — attempting
    /// the create, rather than checking first, has no window between check and use.
    pub fn create(root: &Path, id: &str) -> io::Result<InstanceCgroup> {
        if !root.join("cgroup.controllers").is_file() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is not a cgroup2 mount", root.display()),
            ));
        }
        let cg = InstanceCgroup::of(root, id);
        // Without it a VM runs as well.
        let _ = count_memory(root, BASE);
        std::fs::create_dir_all(&cg.path)?;
        Ok(cg)
    }

    /// Whether the kernel ended something in it because the machine (or a limit above it) was out of
    /// memory: it counts that before the process is gone. `false` where it doesn't count.
    pub fn out_of_memory(&self) -> bool {
        let events = self.path.join("memory.events");
        once_there_is_memory(|| std::fs::read_to_string(&events)).is_ok_and(|s| oom_kills(&s) > 0)
    }

    /// Runs `write`, for which a process in it writes much to a disk. While `may_take` says how many bytes of
    /// file pages it may have at a time, it is slowed down past that to what the kernel gets back. That is
    /// asked again and again: what the machine has left changes meanwhile, and so may what the process has of
    /// its own, which nothing can take back. A limit below that would all but stop it. Where the kernel
    /// doesn't count, it just runs.
    pub fn slowed<T>(&self, may_take: &(dyn Fn() -> Option<u64> + Sync), write: impl FnOnce() -> T) -> T {
        let high = self.path.join("memory.high");
        let read = |file| std::fs::read_to_string(self.path.join(file)).ok();
        // What is in its file pages already makes room for the new ones. The kernel goes on counting those of a
        // deleted file for a second or two, though not in `memory.current`: so no less than all the rest.
        let kept = || {
            let now: u64 = read("memory.current")?.trim().parse().ok()?;
            let stat = read("memory.stat")?;
            let rest = count(&stat, "anon ") + count(&stat, "shmem ");
            Some(now.saturating_sub(file_pages(&stat)).max(rest))
        };
        let set = |limited: &mut bool| {
            let limit = may_take().and_then(|more| Some(kept()? + more));
            if limit.is_some() || *limited {
                let to = limit.map_or("max".to_owned(), |l| l.to_string());
                *limited = std::fs::write(&high, to).is_ok() && limit.is_some();
            }
        };
        let mut limited = false;
        set(&mut limited);
        let (ended, end) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            s.spawn(|| {
                let end = end;
                while end.recv_timeout(RENEW) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    set(&mut limited);
                }
                if limited {
                    let _ = std::fs::write(&high, "max");
                }
            });
            // Dropped once it is written, whichever way.
            let _ended = ended;
            write()
        })
    }

    /// Instance `id`'s cgroup under `root`, whether or not it exists.
    pub fn of(root: &Path, id: &str) -> InstanceCgroup {
        InstanceCgroup {
            path: root.join(BASE).join(id),
        }
    }

    pub fn procs(&self) -> Vec<i32> {
        std::fs::read_to_string(self.path.join("cgroup.procs"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    /// Kills everything inside and removes the cgroup; waits up to `timeout` for it to empty.
    pub fn destroy(&self, timeout: Duration) -> io::Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let kill = self.path.join("cgroup.kill");
        if !kill.is_file() || std::fs::write(&kill, "1").is_err() {
            for pid in self.procs() {
                // SAFETY: plain kill of a pid listed in our own cgroup.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let t0 = Instant::now();
        loop {
            match std::fs::remove_dir(&self.path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) if t0.elapsed() >= timeout => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
}

/// A cgroup for the VM `id` that gives way to everything else on the host, and the idle one it is in: that
/// has a normal weight while somebody waits for the VM ([`IdleCgroup::set_idle`]), and is idle again for the
/// next one.
pub fn behind(root: &Path, id: &str) -> io::Result<(IdleCgroup, InstanceCgroup)> {
    let idle = IdleCgroup::create(root, BASES)?;
    // As in [`InstanceCgroup::create`].
    let _ = count_memory(root, BASES);
    let path = idle.path.join(id);
    std::fs::create_dir_all(&path)?;
    Ok((idle, InstanceCgroup { path }))
}

/// What `read` says, asked again for up to two seconds while there is no memory for the answer: in a cgroup
/// with a limit (a container) that has nothing left, the kernel lets even opening a file fail, until it has
/// back the memory of what it ended.
fn once_there_is_memory<T>(mut read: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        match read() {
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(10));
            }
            done => return done,
        }
    }
}

/// The `oom_kill` count of a `memory.events`.
fn oom_kills(events: &str) -> u64 {
    count(events, "oom_kill ")
}

/// The bytes of files in the page cache, of a `memory.stat` (tmpfs isn't among them: it can't be dropped).
fn file_pages(stat: &str) -> u64 {
    count(stat, "active_file ") + count(stat, "inactive_file ")
}

/// What `text` says after `name`, at the start of a line.
fn count(text: &str, name: &str) -> u64 {
    let n = text.lines().find_map(|l| l.strip_prefix(name));
    n.and_then(|n| n.trim().parse().ok()).unwrap_or(0)
}

/// Every leftover VM's cgroup (reconcile: a crashed daemon's VMs).
pub fn leftovers(root: &Path) -> Vec<InstanceCgroup> {
    let mut v: Vec<_> = [BASE, BASES]
        .into_iter()
        .filter_map(|dir| std::fs::read_dir(root.join(dir)).ok())
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| InstanceCgroup { path: e.path() })
        .collect();
    v.sort_by(|a, b| a.path.cmp(&b.path));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_count_is_asked_for_again_while_there_is_no_memory_for_it() {
        let asked = |refusals: usize, errno: i32| {
            let mut n = 0;
            let done = once_there_is_memory(|| {
                n += 1;
                let refused = n <= refusals;
                if refused {
                    Err(io::Error::from_raw_os_error(errno))
                } else {
                    Ok(())
                }
            });
            (n, done.map_err(|e| e.raw_os_error()))
        };
        assert_eq!(asked(0, libc::ENOMEM), (1, Ok(())));
        assert_eq!(asked(3, libc::ENOMEM), (4, Ok(())));
        // Nobody counts there: that is an answer.
        assert_eq!(asked(3, libc::ENOENT), (1, Err(Some(libc::ENOENT))));
        let (n, last) = asked(usize::MAX, libc::ENOMEM);
        assert!(
            n > 1 && last == Err(Some(libc::ENOMEM)),
            "not for ever: {n} times, {last:?}"
        );
    }

    /// A plain directory stands in for cgroupfs: `create`, `procs`, `leftovers` and the rmdir
    /// path behave the same; the kill fallback reads `cgroup.procs`.
    #[test]
    fn lifecycle_on_a_stand_in_hierarchy() {
        let d = tempfile::tempdir().unwrap();
        let e = InstanceCgroup::create(d.path(), "ins_a").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        assert!(
            !d.path().join(BASE).exists(),
            "nothing is created without a cgroup2 mount"
        );
        std::fs::write(d.path().join("cgroup.controllers"), "").unwrap();
        let cg = InstanceCgroup::create(d.path(), "ins_a").unwrap();
        assert_eq!(cg.path, d.path().join("propel/instances/ins_a"));
        assert_eq!(cg.procs(), Vec::<i32>::new());
        // What it counts, where it does.
        assert!(!cg.out_of_memory());
        let events =
            |oom, kills| format!("low 0\nhigh 0\nmax 9\noom {oom}\noom_kill {kills}\noom_group_kill 7\n");
        for (events, ended) in [(events(0, 0), false), (events(3, 0), false), (events(3, 1), true)] {
            std::fs::write(cg.path.join("memory.events"), events).unwrap();
            assert_eq!(cg.out_of_memory(), ended);
        }
        std::fs::remove_file(cg.path.join("memory.events")).unwrap();
        // A limit for as long as something is written, where it counts what is taken.
        let high = || std::fs::read_to_string(cg.path.join("memory.high")).ok();
        assert_eq!(cg.slowed(&|| Some(50), high), None);
        std::fs::write(cg.path.join("memory.current"), "1000\n").unwrap();
        let stat =
            |inactive| format!("anon 90\nfile 900\nshmem 700\ninactive_file {inactive}\nactive_file 50\n");
        let deleted = 800; // still counted
        for (inactive, limit) in [(150, "850"), (150 + deleted, "840")] {
            std::fs::write(cg.path.join("memory.stat"), stat(inactive)).unwrap();
            assert_eq!(cg.slowed(&|| Some(50), high).unwrap(), limit);
        }
        assert_eq!(high().unwrap(), "max");
        // It follows what may be taken, and what the process has, while it writes.
        std::fs::remove_file(cg.path.join("memory.high")).unwrap();
        let may = std::sync::Mutex::new(None);
        let until = |limit: Option<&str>| {
            let t = Instant::now();
            while high().as_deref() != limit {
                assert!(t.elapsed() < Duration::from_secs(20), "{limit:?}: {:?}", high());
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        cg.slowed(&|| *may.lock().unwrap(), || {
            std::thread::sleep(2 * RENEW);
            assert_eq!(high(), None, "there is enough for all it may take");
            *may.lock().unwrap() = Some(20);
            until(Some("810"));
            std::fs::write(cg.path.join("memory.current"), "3000\n").unwrap();
            until(Some("2020"));
            *may.lock().unwrap() = None;
            until(Some("max"));
            *may.lock().unwrap() = Some(70);
            until(Some("2070"));
        });
        assert_eq!(high().unwrap(), "max");
        std::fs::write(cg.path.join("memory.current"), "1000\n").unwrap();
        for f in ["memory.current", "memory.stat", "memory.high"] {
            std::fs::remove_file(cg.path.join(f)).unwrap();
        }
        // The memory controller is asked for all the way down.
        let control = |dir: &str| d.path().join(dir).join("cgroup.subtree_control");
        for dir in ["", "propel", BASE] {
            std::fs::write(control(dir), "cpu").unwrap();
        }
        InstanceCgroup::create(d.path(), "ins_b").unwrap();
        for dir in ["", "propel", BASE] {
            assert_eq!(std::fs::read_to_string(control(dir)).unwrap(), "+memory", "{dir}");
        }
        assert_eq!(leftovers(d.path()).len(), 2);
        // A real cgroup dir only holds kernel files; rmdir of a non-empty stand-in fails until
        // the timeout.
        std::fs::write(cg.path.join("cgroup.procs"), "999999999\nx\n").unwrap();
        assert_eq!(cg.procs(), vec![999_999_999]);
        assert!(cg.destroy(Duration::from_millis(20)).is_err());
        std::fs::remove_file(cg.path.join("cgroup.procs")).unwrap();
        // With `cgroup.kill` present (Linux >= 5.14) it is written instead of signalling pids.
        std::fs::write(cg.path.join("cgroup.kill"), "").unwrap();
        assert!(cg.destroy(Duration::from_millis(20)).is_err());
        assert_eq!(std::fs::read_to_string(cg.path.join("cgroup.kill")).unwrap(), "1");
        std::fs::remove_file(cg.path.join("cgroup.kill")).unwrap();
        cg.destroy(Duration::from_secs(1)).unwrap();
        cg.destroy(Duration::from_secs(1)).unwrap(); // already gone
        assert_eq!(leftovers(d.path()).len(), 1);
        assert!(leftovers(&d.path().join("nope")).is_empty());
    }

    #[test]
    fn it_says_why_memory_is_not_counted() {
        let d = tempfile::tempdir().unwrap();
        // No cgroup2 mount.
        let why = memory_uncounted(d.path()).unwrap();
        assert!(why.ends_with("has no memory controller of cgroup v2"), "{why}");
        assert_eq!(
            std::fs::read_dir(d.path()).unwrap().count(),
            0,
            "and nothing made"
        );
        std::fs::write(d.path().join("cgroup.controllers"), "memory").unwrap();
        for dir in ["", "propel", BASE] {
            std::fs::create_dir_all(d.path().join(dir)).unwrap();
            std::fs::write(d.path().join(dir).join("cgroup.subtree_control"), "memory pids").unwrap();
        }
        assert_eq!(memory_uncounted(d.path()), None);
        // One on the way down that can't be told to is enough.
        let control = d.path().join("propel/cgroup.subtree_control");
        std::fs::remove_file(&control).unwrap();
        std::fs::create_dir(&control).unwrap();
        assert!(memory_uncounted(d.path()).is_some());
    }

    #[test]
    fn an_unwritable_hierarchy_is_an_error_not_a_panic() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("cgroup.controllers"), "").unwrap();
        // `propel` exists as a file, so `propel/instances` can't be created.
        std::fs::write(d.path().join("propel"), "").unwrap();
        assert!(InstanceCgroup::create(d.path(), "ins_a").is_err());
    }

    /// A stand-in hierarchy: the controller enabled where it wasn't, `cpu.idle` set; without
    /// the file (an old kernel) or a cgroup2 mount it is an error, never a panic.
    #[test]
    fn an_idle_cgroup_is_made_beside_the_instances() {
        let d = tempfile::tempdir().unwrap();
        let create = || IdleCgroup::create(d.path(), DISK);
        let e = create().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        std::fs::write(d.path().join("cgroup.controllers"), "cpu memory").unwrap();
        // No subtree_control at the root: refused.
        assert!(create().is_err());
        std::fs::write(d.path().join("cgroup.subtree_control"), "memory").unwrap();
        std::fs::create_dir_all(d.path().join("propel")).unwrap();
        std::fs::write(d.path().join("propel/cgroup.subtree_control"), "cpu").unwrap();
        // No `cpu.idle` (Linux < 5.15): unsupported.
        let e = create().unwrap_err();
        assert!(e.to_string().contains("cpu.idle"), "{e}");
        // The root had no cpu for its children: it was asked for it; `propel` had it already.
        assert_eq!(
            std::fs::read_to_string(d.path().join("cgroup.subtree_control")).unwrap(),
            "+cpu"
        );
        assert_eq!(
            std::fs::read_to_string(d.path().join("propel/cgroup.subtree_control")).unwrap(),
            "cpu"
        );
        std::fs::write(d.path().join(DISK).join("cpu.idle"), "0").unwrap();
        let cg = create().unwrap();
        assert_eq!(cg.path, d.path().join("propel/disk"));
        assert_eq!(std::fs::read_to_string(cg.path.join("cpu.idle")).unwrap(), "1");
        assert_eq!(cg.procs_file(), d.path().join("propel/disk/cgroup.procs"));
        // A `cpu.idle` that doesn't take the value.
        std::fs::remove_file(cg.path.join("cpu.idle")).unwrap();
        std::fs::create_dir(cg.path.join("cpu.idle")).unwrap();
        assert!(create().is_err());
    }

    /// Its VM is found by the next daemon as any other is.
    #[test]
    fn a_base_is_made_beside_everything_else() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("cgroup.controllers"), "cpu").unwrap();
        std::fs::write(d.path().join("cgroup.subtree_control"), "cpu").unwrap();
        assert!(behind(d.path(), "build-a").is_err(), "no `cpu.idle`");
        assert!(leftovers(d.path()).is_empty());
        let cpu = d.path().join("propel-bases/cpu.idle");
        std::fs::write(&cpu, "0").unwrap();
        let (idle, vm) = behind(d.path(), "build-a").unwrap();
        assert_eq!(vm.path, d.path().join("propel-bases/build-a"));
        assert_eq!(std::fs::read_to_string(&cpu).unwrap(), "1");
        idle.set_idle(false).unwrap();
        assert_eq!(std::fs::read_to_string(&cpu).unwrap(), "0");
        // Its memory is counted like any VM's, so that it is known if the kernel ended it for that.
        let control = |dir: &str| d.path().join(dir).join("cgroup.subtree_control");
        for dir in ["", BASES] {
            std::fs::write(control(dir), "cpu").unwrap();
        }
        behind(d.path(), "build-b").unwrap();
        for dir in ["", BASES] {
            assert_eq!(std::fs::read_to_string(control(dir)).unwrap(), "+memory", "{dir}");
        }
        assert_eq!(std::fs::read_to_string(&cpu).unwrap(), "1", "for the next one");
        std::fs::write(control(""), "cpu memory").unwrap();
        InstanceCgroup::create(d.path(), "ins_a").unwrap();
        let left = leftovers(d.path());
        assert!(left.len() == 3 && left.contains(&vm), "{left:?}");
    }
}
