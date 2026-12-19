//! The restore STEP helper on vsock port 53 (spec §4.4): a port of Gate B's C restore helper,
//! same wire, same order of operations.
//!
//! Per request line: sample `CLOCK_MONOTONIC`/`CLOCK_REALTIME`, take the first `getrandom`
//! output (`ur0`), parse, optionally inject the host seed (`RNDADDENTROPY` credited +
//! `RNDRESEEDCRNG`), `clock_settime(CLOCK_REALTIME)` (not for the target `-`), sample the clocks
//! again, take `ur1`, write `/run/propel-ready`, reply. `CLOCK_MONOTONIC` is never touched. Unlike
//! the C helper a connection may carry several requests, so the two-phase correction can reuse it.

use propel_proto::line::{Line, read_line};
use propel_proto::step::{MAX_LINE_BYTES, StepReady, StepRequest, StepResponse};
use std::io::{self, BufReader, Read, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    Realtime,
    Monotonic,
    Boottime,
}

/// The syscalls STEP needs, so the logic is testable without root or a guest.
pub trait StepSys {
    fn now_ns(&self, clock: Clock) -> i64;
    fn random16(&self) -> [u8; 16];
    /// Credits `seed` to the kernel pool and reseeds the CRNG; the errno on failure.
    fn inject(&self, seed: &[u8]) -> Result<(), i32>;
    /// `clock_settime(CLOCK_REALTIME)`; the errno on failure.
    fn set_realtime(&self, ns: i64) -> Result<(), i32>;
    fn mark_ready(&self, rt_after: i64);
}

/// Answers one request line.
pub fn handle(line: &str, sys: &dyn StepSys) -> StepResponse {
    let mono_before = sys.now_ns(Clock::Monotonic);
    let rt_before = sys.now_ns(Clock::Realtime);
    let ur0 = sys.random16();
    let req = match StepRequest::decode(line) {
        Ok(r) => r,
        Err(_) => return StepResponse::Err("bad request".into()),
    };
    let (inject, inject_err) = match &req.seed {
        None => (0, 0),
        Some(seed) => match sys.inject(seed) {
            Ok(()) => (seed.len() as u32, 0),
            Err(e) => (0, e),
        },
    };
    let rc = req
        .target_unix_ns
        .and_then(|t| sys.set_realtime(t).err())
        .unwrap_or(0);
    let rt_after = sys.now_ns(Clock::Realtime);
    let mono_after = sys.now_ns(Clock::Monotonic);
    let boottime = sys.now_ns(Clock::Boottime);
    let ur1 = sys.random16();
    sys.mark_ready(rt_after);
    StepResponse::Ready(StepReady {
        rc,
        inject,
        inject_err,
        rt_before,
        rt_after,
        mono_before,
        mono_after,
        boottime,
        ur0,
        ur1,
    })
}

/// Serves requests on one connection until EOF. An over-long line is answered `ERR` and ends
/// the connection.
pub fn serve(stream: impl Read + Write, sys: &dyn StepSys) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        match read_line(&mut stream, MAX_LINE_BYTES, &mut line)? {
            Line::Complete => {}
            Line::Eof => return Ok(()),
            Line::TooLong => {
                let w = stream.get_mut();
                w.write_all(StepResponse::Err("line too long".into()).encode().as_bytes())?;
                return w.flush();
            }
        }
        let reply = handle(&String::from_utf8_lossy(&line), sys);
        let w = stream.get_mut();
        w.write_all(reply.encode().as_bytes())?;
        w.flush()?;
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    //! The real syscalls.
    use super::{Clock, StepSys};

    // <linux/random.h>: identical on x86_64 and aarch64 (generic ioctl encoding).
    const RNDADDENTROPY: libc::c_ulong = 0x4008_5203;
    const RNDRESEEDCRNG: libc::c_ulong = 0x5207;

    #[derive(Debug)]
    pub struct RealStep {
        pub ready_file: &'static str,
    }

    /// `Err(errno)` for a failed libc call: the STEP wire reports raw errnos.
    fn check(r: i32) -> Result<(), i32> {
        crate::cvt(r)
            .map(drop)
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))
    }

    impl StepSys for RealStep {
        fn now_ns(&self, clock: Clock) -> i64 {
            let id = match clock {
                Clock::Realtime => libc::CLOCK_REALTIME,
                Clock::Monotonic => libc::CLOCK_MONOTONIC,
                Clock::Boottime => libc::CLOCK_BOOTTIME,
            };
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: valid out-pointer.
            unsafe { libc::clock_gettime(id, &mut ts) };
            ts.tv_sec * 1_000_000_000 + ts.tv_nsec
        }

        fn random16(&self) -> [u8; 16] {
            let mut b = [0u8; 16];
            // SAFETY: writes at most 16 bytes into `b`.
            unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
            b
        }

        fn inject(&self, seed: &[u8]) -> Result<(), i32> {
            // struct rand_pool_info { int entropy_count; int buf_size; __u32 buf[]; }
            let mut info = Vec::with_capacity(8 + seed.len());
            info.extend_from_slice(&((seed.len() * 8) as i32).to_ne_bytes());
            info.extend_from_slice(&(seed.len() as i32).to_ne_bytes());
            info.extend_from_slice(seed);
            // SAFETY: plain open of a device path.
            let fd = unsafe { libc::open(c"/dev/urandom".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
            check(fd)?;
            // SAFETY: `info` is a valid rand_pool_info of buf_size bytes; fd is ours.
            let r = check(unsafe { libc::ioctl(fd, RNDADDENTROPY as _, info.as_ptr()) })
                // SAFETY: a plain reseed ioctl on the same fd.
                .and_then(|()| check(unsafe { libc::ioctl(fd, RNDRESEEDCRNG as _) }));
            // SAFETY: closes the fd opened above.
            unsafe { libc::close(fd) };
            r
        }

        fn set_realtime(&self, ns: i64) -> Result<(), i32> {
            let ts = libc::timespec {
                tv_sec: ns / 1_000_000_000,
                tv_nsec: ns % 1_000_000_000,
            };
            // SAFETY: valid timespec.
            check(unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) })
        }

        fn mark_ready(&self, rt_after: i64) {
            let _ = std::fs::write(self.ready_file, format!("{rt_after}\n"));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn real_clocks_and_rng_work_unprivileged() {
            let s = RealStep {
                ready_file: "/nonexistent/propel-ready",
            };
            let a = s.now_ns(Clock::Monotonic);
            assert!(s.now_ns(Clock::Monotonic) >= a);
            assert!(s.now_ns(Clock::Realtime) > 1_700_000_000_000_000_000);
            assert!(s.now_ns(Clock::Boottime) >= a);
            assert_ne!(s.random16(), s.random16());
            // Unprivileged (or not, in a container): either way a definite answer, never a hang.
            let _ = s.inject(&[1, 2, 3, 4]);
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } != 0 {
                assert_eq!(s.set_realtime(0), Err(libc::EPERM));
                assert_eq!(s.inject(&[1]), Err(libc::EPERM));
            }
            s.mark_ready(1); // an unwritable path is ignored
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        rt: Cell<i64>,
        mono: Cell<i64>,
        rng: Cell<u8>,
        inject_err: Option<i32>,
        settime_err: Option<i32>,
        injected: RefCell<Vec<Vec<u8>>>,
        ready: Cell<Option<i64>>,
        calls: RefCell<Vec<&'static str>>,
    }

    impl StepSys for Fake {
        fn now_ns(&self, c: Clock) -> i64 {
            self.calls.borrow_mut().push(match c {
                Clock::Realtime => "rt",
                Clock::Monotonic => "mono",
                Clock::Boottime => "boot",
            });
            let m = self.mono.get() + 10;
            self.mono.set(m);
            match c {
                Clock::Realtime => self.rt.get(),
                Clock::Monotonic | Clock::Boottime => m,
            }
        }
        fn random16(&self) -> [u8; 16] {
            self.calls.borrow_mut().push("rand");
            self.rng.set(self.rng.get() + 1);
            [self.rng.get(); 16]
        }
        fn inject(&self, seed: &[u8]) -> Result<(), i32> {
            self.calls.borrow_mut().push("inject");
            self.injected.borrow_mut().push(seed.to_vec());
            self.inject_err.map_or(Ok(()), Err)
        }
        fn set_realtime(&self, ns: i64) -> Result<(), i32> {
            self.calls.borrow_mut().push("settime");
            match self.settime_err {
                Some(e) => Err(e),
                None => {
                    self.rt.set(ns);
                    Ok(())
                }
            }
        }
        fn mark_ready(&self, rt: i64) {
            self.calls.borrow_mut().push("ready");
            self.ready.set(Some(rt));
        }
    }

    fn ready(r: StepResponse) -> StepReady {
        match r {
            StepResponse::Ready(r) => r,
            StepResponse::Err(e) => panic!("ERR {e}"),
        }
    }

    #[test]
    fn steps_realtime_in_the_gate_b_order() {
        let f = Fake::default();
        f.rt.set(1_000);
        let r = ready(handle("STEP 86400000001000 -\n", &f));
        assert_eq!(
            *f.calls.borrow(),
            [
                "mono", "rt", "rand", "settime", "rt", "mono", "boot", "rand", "ready"
            ]
        );
        assert_eq!((r.rc, r.inject, r.inject_err), (0, 0, 0));
        assert_eq!((r.rt_before, r.rt_after), (1_000, 86_400_000_001_000));
        assert!(r.mono_after > r.mono_before);
        assert_eq!((r.ur0, r.ur1), ([1; 16], [2; 16]));
        assert_eq!(f.ready.get(), Some(86_400_000_001_000));
        assert!(f.injected.borrow().is_empty());
    }

    #[test]
    fn a_step_without_a_target_leaves_the_clock_alone() {
        let f = Fake::default();
        f.rt.set(1_000);
        let r = ready(handle("STEP - 0102\n", &f));
        assert!(!f.calls.borrow().contains(&"settime"));
        assert_eq!((r.rc, r.inject), (0, 2));
        assert_eq!((r.rt_before, r.rt_after), (1_000, 1_000));
        assert_eq!(f.ready.get(), Some(1_000));
    }

    #[test]
    fn injects_the_seed_before_stepping_and_reports_errnos() {
        let f = Fake::default();
        let r = ready(handle("STEP 5 0102030405\n", &f));
        assert_eq!(r.inject, 5);
        assert_eq!(*f.injected.borrow(), [vec![1, 2, 3, 4, 5]]);
        let pos = |n| f.calls.borrow().iter().position(|c| *c == n).unwrap();
        assert!(pos("inject") < pos("settime"));

        let f = Fake {
            inject_err: Some(libc::EPERM),
            settime_err: Some(libc::EINVAL),
            ..Fake::default()
        };
        f.rt.set(77);
        let r = ready(handle("STEP 5 ff", &f));
        assert_eq!((r.rc, r.inject, r.inject_err), (libc::EINVAL, 0, libc::EPERM));
        assert_eq!(r.rt_after, 77, "a failed settime leaves the clock alone");
    }

    #[test]
    fn bad_requests_are_err_like_the_c_helper() {
        let f = Fake::default();
        assert_eq!(handle("HELLO\n", &f), StepResponse::Err("bad request".into()));
        assert_eq!(handle("STEP x -\n", &f), StepResponse::Err("bad request".into()));
        // Nothing was stepped or marked ready.
        assert!(!f.calls.borrow().contains(&"settime"));
        assert_eq!(f.ready.get(), None);
    }

    #[test]
    fn serve_answers_every_line_on_one_connection() {
        let (mut host, guest) = std::os::unix::net::UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let f = Fake::default();
            serve(guest, &f).unwrap();
            f.rt.get()
        });
        host.write_all(b"STEP 100 -\nSTEP 200 -\nbogus\n").unwrap();
        host.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = String::new();
        host.read_to_string(&mut out).unwrap();
        let replies: Vec<_> = out.lines().map(|l| StepResponse::decode(l).unwrap()).collect();
        assert_eq!(replies.len(), 3);
        assert_eq!(ready(replies[0].clone()).rt_after, 100);
        assert_eq!(ready(replies[1].clone()).rt_before, 100);
        assert_eq!(ready(replies[1].clone()).rt_after, 200);
        assert_eq!(replies[2], StepResponse::Err("bad request".into()));
        assert_eq!(t.join().unwrap(), 200);
    }

    #[test]
    fn serve_rejects_an_overlong_line_and_closes() {
        let (mut host, guest) = std::os::unix::net::UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || serve(guest, &Fake::default()));
        let junk = vec![b'7'; MAX_LINE_BYTES + 10];
        host.write_all(&junk).unwrap();
        let mut out = String::new();
        host.read_to_string(&mut out).unwrap();
        assert_eq!(out, "ERR line too long\n");
        t.join().unwrap().unwrap();
    }
}
