//! How much a thread gets of a busy Mac. macOS goes by classes of work, which each thread sets for itself;
//! another one can only raise it.

use std::ffi::{c_int, c_void};

unsafe extern "C" {
    fn pthread_override_qos_class_start_np(
        thread: libc::pthread_t,
        class: libc::qos_class_t,
        priority: c_int,
    ) -> *mut c_void;
    fn pthread_override_qos_class_end_np(raised: *mut c_void) -> c_int;
}

/// A thread that does what somebody waits for, whatever class it is in: until this is dropped.
#[derive(Debug)]
pub struct Raised(*mut c_void);

// SAFETY: the system lets any thread end it.
unsafe impl Send for Raised {}
// SAFETY: nothing is done with a shared one.
unsafe impl Sync for Raised {}

impl Raised {
    /// `thread` is one of this process. One that has ended isn't raised.
    pub fn of(thread: libc::pthread_t) -> Raised {
        // SAFETY: it takes a thread that is gone for an error, and answers with null.
        Raised(unsafe {
            pthread_override_qos_class_start_np(thread, libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0)
        })
    }
}

impl Drop for Raised {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: from the call above, and ended once.
            unsafe { pthread_override_qos_class_end_np(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::thread::JoinHandleExt;
    use std::sync::mpsc::channel;

    /// What the scheduler has the calling thread at.
    fn priority() -> i32 {
        #[allow(deprecated, reason = "there is no other name for the calling thread")]
        // SAFETY: a live place for the answer, whose size is told.
        unsafe {
            let mut i: libc::thread_extended_info = std::mem::zeroed();
            let mut n = libc::THREAD_EXTENDED_INFO_COUNT;
            let at = (&raw mut i).cast();
            let r = libc::thread_info(
                libc::mach_thread_self(),
                libc::THREAD_EXTENDED_INFO as u32,
                at,
                &mut n,
            );
            assert_eq!(r, 0);
            i.pth_priority
        }
    }

    #[test]
    fn another_thread_raises_one_for_as_long_as_it_waits() {
        let (ask, asked) = channel::<()>();
        let (say, said) = channel();
        let t = std::thread::spawn(move || {
            // SAFETY: it changes the calling thread alone.
            unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
            say.send(priority()).unwrap();
            for () in asked {
                say.send(priority()).unwrap();
            }
        });
        let low = said.recv().unwrap();
        // As much as a thread gets that asks for it itself. In a process that is held down as a whole (a CI
        // runner's, `taskpolicy -c utility`) that is no more than the other class has.
        let high = std::thread::spawn(|| {
            // SAFETY: it changes the calling thread alone.
            unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0) };
            priority()
        });
        let high = high.join().unwrap();
        let now = || {
            ask.send(()).unwrap();
            said.recv().unwrap()
        };
        let raised = Raised::of(t.as_pthread_t());
        assert_eq!(now(), high);
        drop(raised);
        assert_eq!(now(), low);
        drop(ask);
        t.join().unwrap();
    }
}
