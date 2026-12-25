//! All of a VM on one CPU, for as long as its guest's kernel starts on small pages.
//!
//! The kernel clears all of its memory as it starts, on all of its CPUs at once, and where KVM is nested
//! each page of it that isn't part of a huge one traps to the hypervisor below. That takes about 42 µs while
//! one CPU does it. While four do they get in each other's way there, and it takes 290–480 µs: the start of a
//! guest with 800 MiB of its 2 GiB in small pages took 36–43 s that way, and 9 s on one CPU.

use super::Huge;
use std::mem::{size_of, zeroed};

/// A process whose threads all share one CPU, until this is dropped: they get back the ones they had.
#[derive(Debug)]
pub(super) struct OneCpu<'a> {
    process: &'a Huge,
    had: Cpus,
}

impl OneCpu<'_> {
    /// The CPU this thread runs on: one that the scheduler has found free. `None`: the process is gone, or
    /// may not be told.
    pub(super) fn of(process: &Huge) -> Option<OneCpu<'_>> {
        let had = Cpus::of(process.pid)?;
        // SAFETY: it takes nothing.
        let here = usize::try_from(unsafe { libc::sched_getcpu() }).ok();
        let one = here.filter(|&c| had.has(c)).or_else(|| had.first())?;
        let on = OneCpu { process, had };
        on.give(&Cpus::only(one)).then_some(on)
    }

    /// Lets each thread the process has use `cpus`, and those it starts later with it.
    fn give(&self, cpus: &Cpus) -> bool {
        let tasks = std::fs::read_dir(format!("/proc/{}/task", self.process.pid));
        let ids = tasks.into_iter().flatten().flatten();
        let ids = ids.filter_map(|t| t.file_name().to_str()?.parse().ok());
        // Not one that has its id by now.
        self.process.lives() && ids.filter(|&id| !cpus.give(id)).count() == 0
    }
}

impl Drop for OneCpu<'_> {
    fn drop(&mut self) {
        self.give(&self.had);
    }
}

/// Which CPUs a thread may use.
#[derive(Clone, Copy)]
struct Cpus(libc::cpu_set_t);

impl Cpus {
    fn of(id: u32) -> Option<Cpus> {
        // SAFETY: a set of no CPUs is all zeros, and the kernel writes at most its size.
        unsafe {
            let mut set = zeroed();
            let r = libc::sched_getaffinity(id as libc::pid_t, size_of::<libc::cpu_set_t>(), &raw mut set);
            (r == 0).then_some(Cpus(set))
        }
    }

    fn only(cpu: usize) -> Cpus {
        // SAFETY: as in `of`; the CPU is one that a set had.
        unsafe {
            let mut set = zeroed();
            libc::CPU_SET(cpu, &mut set);
            Cpus(set)
        }
    }

    fn has(&self, cpu: usize) -> bool {
        // SAFETY: it looks at a bit that the set has.
        cpu < libc::CPU_SETSIZE as usize && unsafe { libc::CPU_ISSET(cpu, &self.0) }
    }

    fn first(&self) -> Option<usize> {
        (0..libc::CPU_SETSIZE as usize).find(|&c| self.has(c))
    }

    fn give(&self, id: libc::pid_t) -> bool {
        // SAFETY: the kernel reads the set.
        unsafe { libc::sched_setaffinity(id, size_of::<libc::cpu_set_t>(), &raw const self.0) == 0 }
    }
}

impl std::fmt::Debug for Cpus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries((0..libc::CPU_SETSIZE as usize).filter(|&c| self.has(c)))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_on_one_cpu_only_as_long_as_it_is_kept_there() {
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let huge = Huge::open(child.id()).unwrap();
        let cpus = || format!("{:?}", Cpus::of(child.id()).unwrap());
        let had = cpus();
        let on = OneCpu::of(&huge).unwrap();
        let one: Vec<usize> = serde_json::from_str(&cpus()).unwrap();
        assert!(one.len() == 1 && on.had.has(one[0]), "{one:?} of {had}");
        drop(on);
        assert_eq!(cpus(), had);

        child.kill().unwrap();
        child.wait().unwrap();
        assert!(OneCpu::of(&huge).is_none(), "it is gone");
    }
}
