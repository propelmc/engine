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
            enable_cpu(&path)?;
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

/// Enables the cpu controller for `dir`'s children, unless it is already.
fn enable_cpu(dir: &Path) -> io::Result<()> {
    let ctl = dir.join("cgroup.subtree_control");
    let on = std::fs::read_to_string(&ctl)?;
    if on.split_whitespace().any(|c| c == "cpu") {
        return Ok(());
    }
    std::fs::write(&ctl, "+cpu")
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
        std::fs::create_dir_all(&cg.path)?;
        Ok(cg)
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
    let path = idle.path.join(id);
    std::fs::create_dir_all(&path)?;
    Ok((idle, InstanceCgroup { path }))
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
        InstanceCgroup::create(d.path(), "ins_b").unwrap();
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
        behind(d.path(), "build-b").unwrap();
        assert_eq!(std::fs::read_to_string(&cpu).unwrap(), "1", "for the next one");
        InstanceCgroup::create(d.path(), "ins_a").unwrap();
        let left = leftovers(d.path());
        assert!(left.len() == 3 && left.contains(&vm), "{left:?}");
    }
}
