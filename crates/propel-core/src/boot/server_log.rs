//! What a server logs once its boot has seen it ready, for whoever has to say why it failed after that. Its log
//! goes with its VM, and a build's first start ends with that of both: so it is read all along.

use super::TAIL_LINES;
use crate::vsock::Control;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
/// How often to look whether anybody still wants the log.
const LOOK: Duration = Duration::from_millis(200);
/// How long a server's last lines may take to get here after its end.
const LAST_LINES: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(super) struct ServerLog {
    tail: Arc<Mutex<VecDeque<String>>>,
    /// Hangs up when all is read.
    all: mpsc::Receiver<()>,
    is_over: Arc<AtomicBool>,
}

impl ServerLog {
    /// Reads on in the log of the server behind the control socket `uds` at `from`. `tail`: the lines before that.
    pub fn follow(uds: PathBuf, from: u64, tail: VecDeque<String>) -> ServerLog {
        let (reads, all) = mpsc::channel();
        let log = ServerLog {
            tail: Arc::new(Mutex::new(tail)),
            all,
            is_over: Arc::default(),
        };
        let (tail, is_over) = (log.tail.clone(), log.is_over.clone());
        std::thread::spawn(move || {
            let _reads = reads;
            let Ok((mut c, _)) = Control::connect(&uds, CONTROL_TIMEOUT) else {
                return;
            };
            // That the VM has gone is how it mostly ends.
            let _ = c.follow(
                from,
                || (!is_over.load(Ordering::SeqCst)).then_some(LOOK),
                |l, _| {
                    let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                    if tail.len() >= TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(l.text);
                    true
                },
            );
        });
        log
    }

    /// The end of the log: up to its last line if the server has ended.
    pub fn tail(&self) -> Vec<String> {
        let _ = self.all.recv_timeout(LAST_LINES);
        let tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        tail.iter().cloned().collect()
    }
}

impl Drop for ServerLog {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use propel_guest_init::testkit::fake_vm;

    #[test]
    fn keeps_the_end_of_the_log_up_to_the_last_line_of_a_server_that_ended() {
        let vm = fake_vm(0, 0, true, "");
        let from = vm.guest.logs.end();
        let before = (0..TAIL_LINES).map(|n| format!("before {n}")).collect();
        let log = ServerLog::follow(vm.uds.clone(), from, before);
        let (mut c, _) = Control::connect(&vm.uds, CONTROL_TIMEOUT).unwrap();
        let line = "a last word".to_owned();
        let _: serde_json::Value = c
            .call(propel_proto::control::Op::Console { line }, CONTROL_TIMEOUT)
            .unwrap();
        let timeout_ms = 5000;
        let _: serde_json::Value = c
            .call(
                propel_proto::control::Op::Shutdown { timeout_ms },
                CONTROL_TIMEOUT,
            )
            .unwrap();
        let tail = log.tail();
        assert_eq!(tail.len(), TAIL_LINES);
        assert!(tail[0].starts_with("before "), "{tail:?}");
        assert!(tail.iter().any(|l| l.contains("a last word")), "{tail:?}");
    }

    #[test]
    fn has_what_was_there_before_if_the_server_is_gone_already() {
        let d = tempfile::tempdir().unwrap();
        let log = ServerLog::follow(d.path().join("none"), 0, ["it was up".to_owned()].into());
        assert_eq!(log.tail(), ["it was up"]);
    }
}
