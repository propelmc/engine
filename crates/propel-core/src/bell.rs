//! The bell of a process that holds servers: a thread holding one sleeps until something it has to
//! look at happened ([`ring`]) instead of looking every few milliseconds. A ring says only "look
//! again"; what happened is in the flag or the slot it was rung for.
//!
//! What can't ring it (a signal handler, on Linux a VM that ends by itself) is seen at the holder's
//! next look, which [`wait`]'s limit sets.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

static RUNG: Mutex<u64> = Mutex::new(0);
static BELL: Condvar = Condvar::new();

/// How often it has rung: read before looking, and given to [`wait`] after it, so that a ring in
/// between isn't missed.
pub fn heard() -> u64 {
    *RUNG.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes every waiting thread look again.
pub fn ring() {
    *RUNG.lock().unwrap_or_else(PoisonError::into_inner) += 1;
    BELL.notify_all();
}

/// Waits for a ring after the `heard`th, or `at_most`.
pub fn wait(heard: u64, at_most: Duration) {
    let g = RUNG.lock().unwrap_or_else(PoisonError::into_inner);
    drop(BELL.wait_timeout_while(g, at_most, |n| *n == heard));
}

/// Sets a flag its holder looks at, and rings.
pub fn raise(flag: &AtomicBool) {
    flag.store(true, Ordering::SeqCst);
    ring();
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_raised_flag_ends_the_wait_at_once() {
        let flag = Arc::new(AtomicBool::new(false));
        let holder = std::thread::spawn({
            let flag = Arc::clone(&flag);
            move || {
                let started = Instant::now();
                loop {
                    let rung = heard();
                    if flag.load(Ordering::SeqCst) {
                        return started.elapsed();
                    }
                    wait(rung, Duration::from_secs(60));
                }
            }
        });
        std::thread::sleep(Duration::from_millis(20));
        raise(&flag);
        assert!(holder.join().unwrap() < Duration::from_secs(30));
    }

    #[test]
    fn a_ring_before_the_wait_is_not_missed_and_silence_ends_it() {
        let rung = heard();
        ring();
        let started = Instant::now();
        wait(rung, Duration::from_secs(60));
        assert!(started.elapsed() < Duration::from_secs(30));
        // Other tests ring too, so only the end of the wait is checked, not its length.
        wait(heard(), Duration::from_millis(1));
    }
}
