//! The kernel's own tidying of memory, stopped while a guest that booted on small pages runs.
//!
//! Where a host's free memory is in small pieces, its kernel moves pages together, unasked
//! (`vm.compaction_proactiveness`, since Linux 5.9), and a guest's are the easiest ones to move. Each that is
//! moved has to be mapped for the guest again, by both hypervisors where KVM is nested, and as the server runs by
//! then, all of its CPUs ask at once and hold each other up there ([`super::one_cpu`]). A round of 5 s took 206,000
//! pages from a guest, which needed 50 s to get them back. In the worst starts it stood still for 38 and 55 s.
//!
//! It is the same once the server is up: the first round that may run takes what is left to take, 140,000 to
//! 280,000 pages, and the server's ticks took up to 4.5 s for it, whether it had been up for one minute or for seven.
//! So it goes on when no such guest runs any more. That costs the next guest nothing: in six of eight
//! series of 2 to 11 starts with it stopped, the last one lacked fewer blocks than the first, and where it went on
//! beside a server, no free piece of 2 MiB came of it.
//!
//! The rest is moved all the same: what a program asks for (`MADV_COLLAPSE`, a larger pool of huge pages, or a large
//! file that is written: ext4 asks for 2 MiB at once, and wakes the same thread of the kernel), and what
//! `khugepaged` does by itself, which has a setting of its own.
//!
//! Set to 0, the kernel ends a round that it is in, and begins no other. Any other value that is written begins
//! one at once if it finds the memory in pieces (since Linux 5.15; it looks every half second anyway).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

/// How eagerly the kernel tidies up, from 0 (not at all) to 100.
const SETTING: &str = "/proc/sys/vm/compaction_proactiveness";
const OFF: &str = "0";
/// Holds, while it is stopped, the boot this was in and what the setting was.
const RECORD: &str = "compaction_proactiveness.was";
/// Another one after each boot, which resets the setting by itself.
const BOOT: &str = "/proc/sys/kernel/random/boot_id";

static HOST: OnceLock<Tidying> = OnceLock::new();

/// The host's may be stopped from now on, by this process alone, which notes in the run directory `run` what
/// it was. If a killed runtime left it stopped, it goes on.
pub fn may_be_stopped(run: &Path) {
    HOST.get_or_init(|| Tidying::on_host(run, |p| p.into())).go_on();
}

/// It goes on, if a killed runtime left it stopped, whose run directory was `run`: none starts there any more.
/// `host` says where the host's files are.
pub fn goes_on_without(run: &Path, host: impl Fn(&Path) -> PathBuf) {
    Tidying::on_host(run, host).go_on();
}

/// What it was, if a runtime whose run directory is `run` has it stopped, or was killed while it had.
pub fn stopped_from(run: &Path) -> Option<String> {
    Tidying::on_host(run, |p| p.into()).was()
}

/// It goes on, whoever has it stopped: the runtime ends.
pub fn goes_on() {
    if let Some(t) = HOST.get() {
        let _by = t.by();
        t.go_on();
    }
}

/// Stops the host's until the last one of these is dropped. `None`: it is stopped already, or can't be.
pub(super) fn stop() -> Option<Stopped<'static>> {
    HOST.get()?.stop()
}

#[derive(Debug)]
struct Tidying {
    setting: PathBuf,
    record: PathBuf,
    boot: String,
    by: Mutex<By>,
}

#[derive(Debug, Default)]
struct By {
    /// How many have it stopped.
    guests: usize,
    /// The log has it that it can't be stopped here.
    told: bool,
}

/// It is stopped as long as there is one of these.
#[derive(Debug)]
pub(super) struct Stopped<'a>(&'a Tidying);

impl Tidying {
    fn on_host(run: &Path, host: impl Fn(&Path) -> PathBuf) -> Tidying {
        let boot = std::fs::read_to_string(host(Path::new(BOOT))).unwrap_or_default();
        Tidying::of(host(Path::new(SETTING)), run.join(RECORD), &boot)
    }

    fn of(setting: PathBuf, record: PathBuf, boot: &str) -> Tidying {
        Tidying {
            setting,
            record,
            boot: boot.trim().to_owned(),
            by: Mutex::default(),
        }
    }

    fn by(&self) -> std::sync::MutexGuard<'_, By> {
        self.by.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self) -> Option<Stopped<'_>> {
        let mut by = self.by();
        if by.guests == 0 {
            match self.turn_off() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(why) => {
                    if !std::mem::replace(&mut by.told, true) {
                        crate::logln!(
                            "the kernel moves memory while a guest runs on small pages, which may make it slower: {why}"
                        );
                    }
                    return None;
                }
            }
        }
        by.guests += 1;
        Some(Stopped(self))
    }

    /// `false`: it was off.
    fn turn_off(&self) -> Result<bool, String> {
        let failed = |e: std::io::Error| format!("{}: {e}", self.setting.display());
        let was = self.is().map_err(failed)?;
        if was == OFF {
            return Ok(false);
        }
        // Noted first: whoever is killed in between has changed nothing yet.
        let record = format!("{} {was}", self.boot);
        crate::fsx::write_atomic(&self.record, record.as_bytes(), 0o644).map_err(|e| e.to_string())?;
        if let Err(e) = std::fs::write(&self.setting, OFF) {
            let _ = std::fs::remove_file(&self.record);
            return Err(failed(e));
        }
        crate::logln!(
            "the kernel's proactive compaction is off while a guest that booted on small pages runs: {} is {OFF}, \
             it was {was}",
            self.setting.display()
        );
        Ok(true)
    }

    fn is(&self) -> std::io::Result<String> {
        Ok(std::fs::read_to_string(&self.setting)?.trim().to_owned())
    }

    /// What it was, if it was stopped since the host booted, and nobody else has set it since.
    fn was(&self) -> Option<String> {
        let record = std::fs::read_to_string(&self.record).ok()?;
        let (boot, was) = record.split_once(' ')?;
        (boot == self.boot && self.is().is_ok_and(|is| is == OFF)).then(|| was.to_owned())
    }

    fn go_on(&self) {
        if let Some(was) = self.was() {
            let what = self.setting.display();
            if let Err(e) = std::fs::write(&self.setting, &was) {
                // The record stays, for the next one to try.
                crate::logln!("{what} stays {OFF}, it was {was}: {e}");
                return;
            }
            crate::logln!("{what} is {was} again");
        }
        let _ = std::fs::remove_file(&self.record);
    }
}

impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        let mut by = self.0.by();
        by.guests -= 1;
        if by.guests == 0 {
            self.0.go_on();
        }
    }
}

/// It is stopped, on a host whose setting is the file `setting`.
#[cfg(test)]
pub(super) fn stopped(setting: &Path) -> Stopped<'static> {
    let host = Tidying::of(setting.to_owned(), setting.with_extension("was"), "b1");
    Box::leak(Box::new(host)).stop().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Host {
        dir: tempfile::TempDir,
    }

    impl Host {
        fn new() -> Host {
            let dir = tempfile::tempdir().unwrap();
            Host { dir }
        }

        fn setting(&self) -> PathBuf {
            self.dir.path().join("setting")
        }

        /// A runtime on this host, in its boot `boot`.
        fn runtime(&self, boot: &str) -> Tidying {
            Tidying::of(self.setting(), self.dir.path().join("run/was"), boot)
        }

        fn set(&self, to: &str) {
            std::fs::write(self.setting(), to).unwrap();
        }

        /// What it is, and whether there is a record.
        fn is(&self) -> (String, bool) {
            let is = std::fs::read_to_string(self.setting()).unwrap();
            (is, self.dir.path().join("run/was").exists())
        }
    }

    #[test]
    fn the_first_guest_stops_it_and_the_last_one_lets_it_go_on() {
        let h = Host::new();
        h.set("20\n");
        let t = h.runtime("b1\n");
        let (one, two) = (t.stop().unwrap(), t.stop().unwrap());
        assert_eq!(h.is(), ("0".into(), true));
        drop(one);
        assert_eq!(h.is(), ("0".into(), true));
        drop(two);
        assert_eq!(h.is(), ("20".into(), false));
        // And again.
        drop(t.stop().unwrap());
        assert_eq!(h.is(), ("20".into(), false));
    }

    #[test]
    fn what_somebody_else_sets_stays() {
        let h = Host::new();
        h.set("20\n");
        let t = h.runtime("b1");
        let one = t.stop().unwrap();
        h.set("50\n");
        drop(one);
        assert_eq!(h.is(), ("50\n".into(), false));
        h.set("0\n");
        assert!(t.stop().is_none());
        assert_eq!(h.is(), ("0\n".into(), false));
    }

    #[test]
    fn what_a_killed_runtime_left_is_set_back_in_the_same_boot_only() {
        let h = Host::new();
        h.set("35");
        std::mem::forget(h.runtime("b1").stop().unwrap());
        assert_eq!(h.is(), ("0".into(), true));
        h.runtime("b1\n").go_on();
        assert_eq!(h.is(), ("35".into(), false));

        // After a reboot it is as the host's configuration has it, also if that is 0.
        std::mem::forget(h.runtime("b1").stop().unwrap());
        h.runtime("b2").go_on();
        assert_eq!(h.is(), ("0".into(), false));
    }

    #[test]
    fn what_cant_be_set_back_is_left_to_the_next_runtime() {
        use std::os::unix::fs::PermissionsExt;
        let h = Host::new();
        h.set("35");
        let mode = |m| std::fs::set_permissions(h.setting(), std::fs::Permissions::from_mode(m)).unwrap();
        let one = h.runtime("b1");
        let stopped = one.stop().unwrap();
        assert_eq!(one.was().as_deref(), Some("35"));
        mode(0o444);
        drop(stopped);
        // Root ignores the mode.
        if !crate::is_root() {
            assert_eq!(h.is(), ("0".into(), true));
        }
        mode(0o644);
        h.runtime("b1").go_on();
        assert_eq!(h.is(), ("35".into(), false));
        assert_eq!(h.runtime("b1").was(), None);
    }

    #[test]
    fn a_runtime_that_ends_sets_it_back_with_guests_still_starting() {
        let h = Host::new();
        h.set("20");
        let t = h.runtime("b1");
        let one = t.stop().unwrap();
        t.go_on();
        assert_eq!(h.is(), ("20".into(), false));
        drop(one);
        assert_eq!(h.is(), ("20".into(), false));
    }

    #[test]
    fn a_host_where_it_cant_be_stopped_goes_without() {
        // A kernel that doesn't have it.
        let h = Host::new();
        let t = h.runtime("b1");
        assert!(t.stop().is_none() && t.stop().is_none());
        assert!(t.by().told && !h.dir.path().join("run/was").exists());
        // One that can't be told: `/proc/sys` is read-only in a container.
        let record = h.dir.path().join("run/was");
        let read_only = Tidying::of("/proc/version".into(), record.clone(), "b1");
        assert!(read_only.stop().is_none());
        assert!(!record.exists(), "nothing is to be set back");
        // What it was can't be noted: it stays as it is.
        h.set("20");
        std::fs::write(h.dir.path().join("dir"), "in the way").unwrap();
        let unnoted = Tidying::of(h.setting(), h.dir.path().join("dir/was"), "b1");
        assert!(unnoted.stop().is_none());
        assert_eq!(h.is(), ("20".into(), false));
        // A runtime that never asked for it to be stopped doesn't touch it.
        assert!(HOST.get().is_some() || stop().is_none());
    }
}
