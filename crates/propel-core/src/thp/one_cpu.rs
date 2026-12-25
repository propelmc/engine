//! All of a VM on one CPU, for as long as its guest's kernel starts on small pages.
//!
//! The kernel clears all of its memory as it starts, on all of its CPUs at once, and where KVM is nested
//! each page of it that isn't part of a huge one traps to the hypervisor below. That takes about 42 µs while
//! one CPU does it. While four do they get in each other's way there, and it takes 290–480 µs: the start of a
//! guest with 800 MiB of its 2 GiB in small pages took 36–43 s that way, and 9 s on one CPU.

use super::Huge;
use std::collections::BTreeSet;
use std::io;
use std::mem::{size_of, zeroed};
use std::time::Duration;

/// How often the CPUs are given back until all threads have them, and the pause between two times. It takes
/// a file to read which threads there are, and for a moment this process may have none left to open.
const GIVE_BACK_TIMES: u32 = 20;
const GIVE_BACK_EVERY: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 250 });

/// The threads of process `pid`.
type Threads<'a> = dyn Fn(u32) -> io::Result<Vec<libc::pid_t>> + 'a;

/// A process whose threads all share one CPU, until this is dropped: they get back the ones they had. Those
/// that the service it runs in is given meanwhile aren't among them.
pub(super) struct OneCpu<'a> {
    /// What the log calls the guest.
    id: &'a str,
    process: &'a Huge,
    threads: &'a Threads<'a>,
    had: Cpus,
}

impl<'a> OneCpu<'a> {
    /// The CPU this thread runs on: one that the scheduler has found free. `None`: the process is gone, or
    /// may not be told.
    pub(super) fn of(id: &'a str, process: &'a Huge) -> Option<OneCpu<'a>> {
        OneCpu::told_by(&threads, id, process)
    }

    /// [`OneCpu::of`], the process having the threads that `threads` says.
    fn told_by(threads: &'a Threads<'a>, id: &'a str, process: &'a Huge) -> Option<OneCpu<'a>> {
        // It would have to be known for the way back, too.
        threads(process.pid).ok()?;
        let had = Cpus::of(process.pid)?;
        // SAFETY: it takes nothing.
        let here = usize::try_from(unsafe { libc::sched_getcpu() }).ok();
        let one = here.filter(|&c| had.has(c)).or_else(|| had.first())?;
        let on = OneCpu {
            id,
            process,
            threads,
            had,
        };
        on.give(&Cpus::only(one)).is_ok().then_some(on)
    }

    /// Lets each thread the process has use `cpus`, and those it starts later with it. An error: not all of
    /// them have them, as far as is known.
    fn give(&self, cpus: &Cpus) -> io::Result<()> {
        let mut given = BTreeSet::new();
        let mut refused = Ok(());
        loop {
            let all = (self.threads)(self.process.pid)?;
            // Not one that has its id by now.
            if !self.process.lives() {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            let new: Vec<_> = all.into_iter().filter(|&id| given.insert(id)).collect();
            // One that hadn't got them yet may have started another meanwhile, which has what that one had.
            if new.is_empty() {
                return refused;
            }
            for id in new {
                match cpus.give(id) {
                    // It ended.
                    Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {}
                    Err(e) => refused = Err(e),
                    Ok(()) => {}
                }
            }
        }
    }

    /// Gives all threads the CPUs back that they had: again and again until they have them, or the process is
    /// gone. An error: they still share one.
    fn give_back(&self) -> io::Result<()> {
        let mut times = 1;
        loop {
            match self.give(&self.had) {
                Err(_) if !self.process.lives() => return Ok(()),
                Err(_) if times < GIVE_BACK_TIMES => {}
                r => return r,
            }
            times += 1;
            std::thread::sleep(GIVE_BACK_EVERY);
        }
    }
}

impl Drop for OneCpu<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.give_back() {
            crate::logln!(
                "{}: the guest stays on one CPU, and is slow, until it is started again: giving it back the \
                 others failed: {e}",
                self.id
            );
        }
    }
}

fn threads(pid: u32) -> io::Result<Vec<libc::pid_t>> {
    let mut all = Vec::new();
    for t in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        all.extend(
            t?.file_name()
                .to_str()
                .and_then(|id| id.parse::<libc::pid_t>().ok()),
        );
    }
    Ok(all)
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

    fn give(&self, id: libc::pid_t) -> io::Result<()> {
        // SAFETY: the kernel reads the set.
        match unsafe { libc::sched_setaffinity(id, size_of::<libc::cpu_set_t>(), &raw const self.0) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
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
    use std::cell::Cell;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};

    /// A process of several threads, as Firecracker is: this test binary run again. It starts one more, from
    /// one it has, each time it is told to.
    struct Many {
        child: Child,
        more: ChildStdin,
        says: BufReader<std::process::ChildStdout>,
    }

    const HELPER: &str = "PROPEL_TEST_MANY_THREADS";

    #[test]
    #[allow(
        clippy::disallowed_macros,
        reason = "the helper's stdout is what the other tests read"
    )]
    fn many_threads() {
        if std::env::var_os(HELPER).is_none() {
            return;
        }
        let rest = || std::thread::sleep(Duration::from_secs(60));
        (0..4).for_each(|_| drop(std::thread::spawn(rest)));
        println!("started");
        for l in std::io::stdin().lines() {
            l.unwrap();
            std::thread::spawn(rest);
            println!("started");
        }
    }

    impl Many {
        fn start() -> Many {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "thp::one_cpu::tests::many_threads", "--nocapture"])
                .env(HELPER, "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut m = Many {
                more: child.stdin.take().unwrap(),
                says: BufReader::new(child.stdout.take().unwrap()),
                child,
            };
            m.started();
            m
        }

        fn started(&mut self) {
            let mut l = String::new();
            while !l.ends_with("started\n") {
                l.clear();
                assert!(self.says.read_line(&mut l).unwrap() > 0, "the helper ended early");
            }
        }

        fn one_more(&mut self) {
            self.more.write_all(b"\n").unwrap();
            self.started();
        }

        /// The CPUs of each of its threads.
        fn cpus(&self) -> Vec<Vec<usize>> {
            let of = |id: libc::pid_t| format!("{:?}", Cpus::of(id as u32).unwrap());
            let all = threads(self.child.id()).unwrap();
            all.into_iter()
                .map(|id| serde_json::from_str(&of(id)).unwrap())
                .collect()
        }
    }

    impl Drop for Many {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn a_process_is_on_one_cpu_only_as_long_as_it_is_kept_there() {
        let mut p = Many::start();
        let huge = Huge::open(p.child.id()).unwrap();
        let had = p.cpus();
        assert!(had.len() >= 5 && had.iter().all(|c| *c == had[0]), "{had:?}");

        let on = OneCpu::of("test", &huge).unwrap();
        let one = p.cpus();
        assert!(
            one[0].len() == 1 && had[0].contains(&one[0][0]),
            "{one:?} of {had:?}"
        );
        // One that it starts now, too.
        p.one_more();
        let all = p.cpus();
        assert_eq!(all, vec![one[0].clone(); had.len() + 1]);
        drop(on);
        assert_eq!(p.cpus(), vec![had[0].clone(); had.len() + 1]);

        drop(p);
        assert!(OneCpu::of("test", &huge).is_none(), "it is gone");
    }

    /// Which threads there are can't be read for a moment, and one starts while the others get their CPUs back.
    #[test]
    fn all_threads_get_their_cpus_back_though_it_fails_at_first() {
        let p = Many::start();
        let huge = Huge::open(p.child.id()).unwrap();
        let had = p.cpus();
        let (fails, seen) = (Cell::new(0), Cell::new(usize::MAX));
        let told = |pid| {
            if fails.get() > 0 {
                fails.set(fails.get() - 1);
                return Err(io::Error::from_raw_os_error(libc::EMFILE));
            }
            let mut all = threads(pid)?;
            // Each time one more is there.
            all.truncate(seen.get());
            seen.set(seen.get().saturating_add(1));
            Ok(all)
        };
        let on = OneCpu::told_by(&told, "test", &huge).unwrap();
        assert!(p.cpus().iter().all(|c| c.len() == 1), "{:?}", p.cpus());
        fails.set(3);
        seen.set(1);
        drop(on);
        assert_eq!(p.cpus(), had);
    }

    /// Then it stays on one, and the log says so.
    #[test]
    fn a_process_whose_cpus_cant_be_given_back_is_tried_for_a_while() {
        let p = Many::start();
        let huge = Huge::open(p.child.id()).unwrap();
        let had = p.cpus();
        let (readable, tries) = (Cell::new(true), Cell::new(0));
        let told = |pid| {
            tries.set(tries.get() + 1);
            // One of them ended just now: that is no failure.
            match readable.get() {
                true => threads(pid).map(|all| [vec![libc::pid_t::MAX], all].concat()),
                false => Err(io::Error::from_raw_os_error(libc::EMFILE)),
            }
        };
        let why = |on: &OneCpu| on.give_back().unwrap_err().raw_os_error();
        let mut on = OneCpu::told_by(&told, "test", &huge).unwrap();
        // The kernel refuses it: this host has no such CPU.
        let cpus = std::mem::replace(&mut on.had, Cpus::only(libc::CPU_SETSIZE as usize - 1));
        assert_eq!(why(&on), Some(libc::EINVAL));
        on.had = cpus;
        drop(on);
        assert_eq!(p.cpus(), had);

        // Which threads there are can't be read any more.
        let on = OneCpu::told_by(&told, "test", &huge).unwrap();
        readable.set(false);
        tries.set(0);
        assert_eq!((why(&on), tries.get()), (Some(libc::EMFILE), GIVE_BACK_TIMES));
        drop(on);
        assert_eq!(tries.get(), 2 * GIVE_BACK_TIMES);
        assert!(p.cpus().iter().all(|c| c.len() == 1), "{:?}", p.cpus());
    }

    /// Its threads' ids may be another's by then: nothing is done to those, nor said.
    #[test]
    fn a_process_that_is_gone_gets_nothing_back() {
        let p = Many::start();
        let huge = Huge::open(p.child.id()).unwrap();
        let mine = std::process::id();
        let on = OneCpu::of("test", &huge).unwrap();
        drop(p);
        on.give_back().unwrap();
        let another = |_| threads(mine);
        let on = OneCpu {
            threads: &another,
            id: on.id,
            process: on.process,
            had: on.had,
        };
        let had = Cpus::of(mine).unwrap();
        let e = on.give(&Cpus::only(had.first().unwrap())).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ESRCH));
        assert_eq!(format!("{:?}", Cpus::of(mine).unwrap()), format!("{had:?}"));
        on.give_back().unwrap();
    }

    /// Never on one CPU without a way back.
    #[test]
    fn a_process_whose_threads_nobody_knows_is_left_as_it_is() {
        let p = Many::start();
        let huge = Huge::open(p.child.id()).unwrap();
        let had = p.cpus();
        let unknown = |_| Err(io::Error::from_raw_os_error(libc::EMFILE));
        assert!(OneCpu::told_by(&unknown, "test", &huge).is_none());
        assert_eq!(p.cpus(), had);
    }
}
