//! The daemon's startup reconcile (spec §3.2): a belt-and-braces sweep after a previous daemon,
//! whose VMs PDEATHSIG should already have killed.
//!
//! 1. give the previous daemon's VMs [`DYING_GRACE`] to finish dying, then kill every process
//!    left in an instance cgroup, and every Firecracker whose cwd is under `run/instances` (each
//!    one counts in `orphans_killed`: 0 when PDEATHSIG did its job);
//! 2. remove the instances' and builds' directories in `run/instances` (their slots torn down), staging, scratch and orphan hot files
//!    ([`crate::daemon::sweep`]);
//! 3. tear down every slot netns nobody holds;
//! 4. hand back the hugepages a previous daemon grew.

use crate::daemon::sweep;
use crate::instance::host::{cleanup, release_pool};
use crate::net::slots::{NETNS_DIR, SlotManager, SlotNet, lock_dir};
use crate::store::{Store, instances_dir};
use propel_proto::api::ReconcileReport;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long reconcile lets a previous daemon's VMs finish dying. PDEATHSIG kills them the
/// moment it dies, but a VM tearing down gigabytes of guest memory still runs for a while, and
/// systemd restarts a crashed daemon within 100 ms: one still exiting isn't an orphan.
const DYING_GRACE: Duration = Duration::from_secs(3);

/// Polls `quiet` until it holds or `grace` is over; whether it held.
fn settle(grace: Duration, mut quiet: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + grace;
    loop {
        if quiet() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn n(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

pub(super) fn run(store: &Store, net: SlotNet) -> ReconcileReport {
    let mut r = ReconcileReport::default();
    let root = instances_dir(&store.run);
    settle(DYING_GRACE, || !crate::vmm::any_left(&root));
    r.orphans_killed += crate::vmm::end_known();
    if let Ok(rd) = std::fs::read_dir(&root) {
        let ours = |e: &std::fs::DirEntry| e.file_name().to_str().is_some_and(crate::instance::is_vm_id);
        for e in rd.flatten().filter(ours) {
            r.orphans_killed += cleanup(&e.path(), net);
            r.instances_removed += 1;
        }
    }
    r.orphans_killed += crate::vmm::end_strays(&root);
    let s = sweep::run(store);
    r.staging_removed = s.staging;
    r.scratch_removed = s.scratch;
    r.hot_files_removed = s.hot_files;
    let mgr = SlotManager {
        net,
        runner: &crate::setup::RealRunner,
    };
    r.slots_torn_down = mgr
        .reconcile(Path::new(NETNS_DIR), &lock_dir())
        .map_or(0, |v| n(v.len()));
    release_pool(&store.run, 0);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settle_waits_for_quiet_and_gives_up_at_the_grace() {
        let mut n = 0;
        assert!(settle(Duration::from_secs(5), || {
            n += 1;
            n == 3
        }));
        assert_eq!(n, 3);
        let t = Instant::now();
        assert!(!settle(Duration::from_millis(60), || false));
        assert!(t.elapsed() >= Duration::from_millis(60));
    }
}
