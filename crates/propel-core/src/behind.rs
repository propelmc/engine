//! Work that gives way to everything else on this machine, until somebody waits for it: a base that is being
//! made ([`crate::daemon::bases`]).
//!
//! It is one thread's, which has a VM for most of the time. Both only get the CPU that nobody else wants.
//! So whoever waits, for its result or for its end, would wait for whatever keeps the machine busy too:
//! [`Behind::hurry`] has it treated as any other work from then on. [`Behind::end`] does that as well, sets
//! the thread's cancel flag and takes its VM away, so that whatever the thread asks of that is over at once.
//! Neither waits for the work, and both hold for a VM that it starts later.
//!
//! A request may also wait for a lock that the thread holds, and nobody can tell. So the thread takes one
//! that requests take too only as any other work ([`up_front`]).

use std::cell::RefCell;
use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

thread_local! {
    /// The work of this thread, if that gives way.
    static HERE: RefCell<Weak<Behind>> = const { RefCell::new(Weak::new()) };
}

/// A VM, as whoever waits for it has it. It may have ended.
pub trait Running: Debug + Send + Sync {
    /// Kills it.
    fn end(&self);
    /// It gives way to nothing any more.
    fn hurry(&self);
}

/// See the module's docs.
#[derive(Debug)]
pub struct Behind {
    /// Set once it is to end: the thread's cancel flag ([`crate::boot::with_cancel`]).
    pub cancel: Arc<AtomicBool>,
    thread: Thread,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    hurried: bool,
    /// There is an [`UpFront`].
    up_front: bool,
    vm: Option<Arc<dyn Running>>,
}

impl Behind {
    /// The work of the calling thread, from now on.
    pub fn here() -> Arc<Behind> {
        rank(false);
        let work = Arc::new(Behind {
            cancel: Arc::default(),
            thread: Thread::current(),
            state: Mutex::default(),
        });
        HERE.set(Arc::downgrade(&work));
        work
    }

    fn go_up_front(&self, mut s: MutexGuard<'_, State>) {
        s.up_front = true;
        #[cfg(target_os = "linux")]
        renice(self.thread.id);
        #[cfg(not(target_os = "linux"))]
        rank(true);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// It has this VM now.
    pub fn runs(&self, vm: Arc<dyn Running>) {
        let hurried = {
            let mut s = self.lock();
            s.vm = Some(vm.clone());
            s.hurried
        };
        if self.is_ended() {
            vm.end();
        } else if hurried {
            vm.hurry();
        }
    }

    /// Whether it was to end ([`Behind::end`]).
    pub fn is_ended(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// It is to end, and somebody waits for that.
    pub fn end(&self) {
        crate::bell::raise(&self.cancel);
        let vm = self.lock().vm.clone();
        if let Some(vm) = vm {
            vm.end();
        }
        self.hurry();
    }

    /// Somebody waits for it.
    pub fn hurry(&self) {
        let vm = {
            let mut s = self.lock();
            if std::mem::replace(&mut s.hurried, true) {
                return;
            }
            s.vm.clone()
        };
        self.thread.hurry();
        if let Some(vm) = vm {
            vm.hurry();
        }
    }
}

/// While it is there, the thread that made it ranks as any other does.
#[derive(Debug)]
pub struct UpFront(Option<Arc<Behind>>);

/// For a lock that a request may wait for: made before that is taken, and dropped after it.
pub fn up_front() -> UpFront {
    let work = HERE.with_borrow(Weak::upgrade).filter(|w| {
        let s = w.lock();
        let is_behind = !s.hurried && !s.up_front;
        is_behind.then(|| w.go_up_front(s)).is_some()
    });
    UpFront(work)
}

impl Drop for UpFront {
    fn drop(&mut self) {
        let Some(work) = &self.0 else { return };
        let mut s = work.lock();
        s.up_front = false;
        // Whoever waits by now has raised it, or is about to.
        if !s.hurried {
            rank(false);
        }
    }
}

/// Puts the calling thread behind everything else that runs. On Linux that is `nice 19`, which the
/// threads and processes it starts inherit, and `rushed` changes nothing. On macOS each thread sets its own:
/// the class of work nobody waits for, which may run on the slow cores alone, or the default one while
/// `rushed` (a request waits for the result). `setpriority` would renice the whole process there.
pub fn rank(rushed: bool) {
    #[cfg(target_os = "linux")]
    // SAFETY: setpriority on the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
    #[cfg(target_os = "macos")]
    {
        let class = if rushed {
            libc::qos_class_t::QOS_CLASS_DEFAULT
        } else {
            libc::qos_class_t::QOS_CLASS_UTILITY
        };
        // SAFETY: it changes the calling thread alone.
        unsafe {
            libc::pthread_set_qos_class_self_np(class, 0);
        }
    }
    let _ = rushed;
}

/// A thread of this process.
#[derive(Debug)]
struct Thread {
    #[cfg(target_os = "linux")]
    id: libc::pid_t,
    #[cfg(target_os = "macos")]
    id: libc::pthread_t,
    #[cfg(target_os = "macos")]
    raised: std::sync::OnceLock<propel_vmhost::class::Raised>,
}

impl Thread {
    fn current() -> Thread {
        Thread {
            #[cfg(target_os = "linux")]
            // SAFETY: no preconditions.
            id: unsafe { libc::gettid() },
            #[cfg(target_os = "macos")]
            // SAFETY: no preconditions.
            id: unsafe { libc::pthread_self() },
            #[cfg(target_os = "macos")]
            raised: std::sync::OnceLock::new(),
        }
    }

    fn hurry(&self) {
        #[cfg(target_os = "linux")]
        renice(self.id);
        // Until this value goes.
        #[cfg(target_os = "macos")]
        self.raised
            .get_or_init(|| propel_vmhost::class::Raised::of(self.id));
    }
}

/// Gives the thread `id` the weight that threads usually have.
#[cfg(target_os = "linux")]
pub fn renice(id: libc::pid_t) {
    // SAFETY: setpriority on a thread, which may be gone.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, id.cast_unsigned(), 0);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[derive(Debug, Default)]
    struct Vm {
        ends: AtomicU32,
        hurries: AtomicU32,
    }

    impl Running for Vm {
        fn end(&self) {
            self.ends.fetch_add(1, Ordering::SeqCst);
        }
        fn hurry(&self) {
            self.hurries.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Vm {
        fn asked(&self) -> (u32, u32) {
            (
                self.ends.load(Ordering::SeqCst),
                self.hurries.load(Ordering::SeqCst),
            )
        }
    }

    /// `f` on a thread of its own: its rank is changed.
    fn aside(f: impl FnOnce() + Send) {
        std::thread::scope(|s| s.spawn(f).join().unwrap());
    }

    #[test]
    fn whoever_waits_is_heard_whenever_it_has_a_vm() {
        aside(|| {
            let (b, first, next) = (Behind::here(), Arc::new(Vm::default()), Arc::new(Vm::default()));
            b.runs(first.clone());
            assert_eq!(first.asked(), (0, 0));
            b.hurry();
            b.hurry();
            assert_eq!(first.asked(), (0, 1), "once is enough");
            b.runs(next.clone());
            assert_eq!(next.asked(), (0, 1), "asked before it was there");
            assert!(!b.is_ended());
            b.end();
            assert!(b.is_ended());
            assert_eq!((first.asked(), next.asked()), ((0, 1), (1, 1)));
            let late = Arc::new(Vm::default());
            b.runs(late.clone());
            assert_eq!(late.asked(), (1, 0));

            // Its end is waited for too.
            let (b, vm) = (Behind::here(), Arc::new(Vm::default()));
            b.runs(vm.clone());
            b.end();
            assert_eq!(vm.asked(), (1, 1));
            // Without one there is only the thread.
            Behind::here().end();
        });
    }

    /// How the calling thread ranks: its nice value, or its class of work.
    #[cfg(target_os = "linux")]
    fn rank_now() -> i32 {
        // SAFETY: it reads the calling thread's.
        unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_goes_behind_and_another_brings_it_back() {
        aside(|| {
            let b = Behind::here();
            assert_eq!(rank_now(), 19);
            std::thread::scope(|s| s.spawn(|| b.hurry()).join().unwrap());
            // SAFETY: no preconditions.
            let is_root = unsafe { libc::geteuid() } == 0;
            assert_eq!(rank_now(), if is_root { 0 } else { 19 });
        });
    }

    /// Whether the thread has said that it goes behind again: only root may take its nice value back.
    fn is_up_front(b: &Behind) -> bool {
        b.lock().up_front
    }

    #[test]
    fn a_lock_is_taken_as_any_other_work_takes_it() {
        // This thread gives way to nobody.
        assert!(up_front().0.is_none());
        aside(|| {
            let b = Behind::here();
            {
                let outer = up_front();
                assert!(outer.0.is_some() && is_up_front(&b));
                // A lock within a lock changes nothing.
                drop(up_front());
                assert!(is_up_front(&b));
            }
            assert!(!is_up_front(&b));
            #[cfg(target_os = "linux")]
            assert_eq!(rank_now(), 19);

            // Somebody comes to wait meanwhile: it stays as they want it.
            let lock = up_front();
            b.hurry();
            drop(lock);
            // SAFETY: no preconditions.
            #[cfg(target_os = "linux")]
            assert_eq!(rank_now(), if unsafe { libc::geteuid() } == 0 { 0 } else { 19 });
            assert!(up_front().0.is_none(), "it gives way to nobody any more");

            // The work is over.
            drop(b);
            assert!(up_front().0.is_none());
        });
    }

    /// What [`propel_vmhost::class::Raised`] does to a thread is that module's to test.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_thread_goes_behind_and_another_brings_it_back() {
        aside(|| {
            let b = Behind::here();
            let mut class = libc::qos_class_t::QOS_CLASS_DEFAULT;
            // SAFETY: it reads the calling thread's, into a place of that type.
            let r = unsafe {
                libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, std::ptr::null_mut())
            };
            assert_eq!(
                (r, class as u32),
                (0, libc::qos_class_t::QOS_CLASS_UTILITY as u32)
            );
            assert!(b.thread.raised.get().is_none());
            std::thread::scope(|s| s.spawn(|| b.hurry()).join().unwrap());
            assert!(b.thread.raised.get().is_some());
        });
    }
}
