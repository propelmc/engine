//! The guest's serial console: as much of a 16550 as a kernel needs to print, into a log file.
//! Nothing is ever typed into it.

use crate::device::Irq;
use crate::state::Serial as State;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

/// How large the log gets, and how much of its end is kept then: a guest can print for as long as it
/// runs.
const LARGEST: u64 = 4 << 20;
const KEPT: u64 = 1 << 20;

/// The log: what was printed last.
#[derive(Debug)]
pub struct Log {
    file: File,
    size: u64,
}

impl Log {
    /// Goes on with the file at `p`, if there is one.
    pub fn open(p: &Path) -> io::Result<Log> {
        let file = File::options().create(true).read(true).append(true).open(p)?;
        let size = file.metadata()?.len();
        Ok(Log { file, size })
    }
}

impl Write for Log {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if self.size >= LARGEST {
            let mut end = vec![0; KEPT as usize];
            self.file.read_exact_at(&mut end, self.size - KEPT)?;
            self.file.set_len(0)?;
            self.size = 0;
            self.file.write_all(&end)?;
            self.size = KEPT;
        }
        let n = self.file.write(b)?;
        self.size += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Its interrupt when it can send again.
const EMPTY: u8 = 2;
/// The line control bit that shows the divisor in place of the first two registers.
const DIVISOR: u8 = 0x80;

pub struct Serial {
    out: Box<dyn Write + Send>,
    pub state: State,
    irq: Arc<dyn Irq>,
    line: u32,
}

impl std::fmt::Debug for Serial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Serial({:?})", self.state)
    }
}

impl Serial {
    pub fn new(out: Box<dyn Write + Send>, irq: Arc<dyn Irq>, line: u32) -> Serial {
        Serial {
            out,
            state: State::default(),
            irq,
            line,
        }
    }

    /// Goes on as a snapshot left it.
    pub fn restore(&mut self, state: State) {
        self.state = state;
        self.irq.set(self.line, state.empty);
    }

    pub fn read(&mut self, reg: u64) -> u8 {
        match reg {
            1 if self.state.line & DIVISOR == 0 => self.state.interrupts,
            // Why there is an interrupt; reading that it can send again ends that one.
            2 if std::mem::take(&mut self.state.empty) => {
                self.irq.set(self.line, false);
                EMPTY
            }
            2 => 1,
            3 => self.state.line,
            5 => 0x60, // everything is sent
            6 => 0xb0, // the other side is there
            _ => 0,
        }
    }

    pub fn write(&mut self, reg: u64, v: u8) {
        match reg {
            0 if self.state.line & DIVISOR == 0 => {
                // A full disk loses the log, not the server.
                let _ = self.out.write_all(&[v]);
            }
            1 if self.state.line & DIVISOR == 0 => self.state.interrupts = v & 15,
            3 => {
                self.state.line = v;
                return;
            }
            _ => return,
        }
        self.state.empty = self.state.interrupts & EMPTY != 0;
        self.irq.set(self.line, self.state.empty);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::testkit::Lines;

    #[test]
    fn what_the_guest_prints_is_logged() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let (log, lines) = (Log::open(f.path()).unwrap(), Arc::new(Lines::default()));
        let mut s = Serial::new(Box::new(log), lines.clone(), 5);
        // The speed isn't text.
        s.write(3, DIVISOR | 3);
        s.write(0, 13);
        s.write(1, 1);
        assert_eq!(s.read(1), 0);
        s.write(3, 3);
        assert_eq!((s.read(3), s.read(5), s.read(6), s.read(7)), (3, 0x60, 0xb0, 0));
        for b in b"ok" {
            s.write(0, *b);
        }
        assert!(!lines.high(5));
        assert_eq!(s.read(2), 1, "no interrupt");
        s.write(1, 0xff);
        assert_eq!(s.read(1), 15);
        assert!(lines.high(5));
        s.write(0, b'\n');
        let there = Arc::new(Lines::default());
        let mut clone = Serial::new(Box::new(std::io::sink()), there.clone(), 5);
        clone.restore(s.state);
        assert!(
            there.high(5) && clone.state == s.state,
            "a clone hears of it, too"
        );
        assert_eq!(s.read(2), EMPTY);
        assert!(!lines.high(5));
        assert_eq!(s.read(2), 1);
        s.write(7, 9);
        assert_eq!(std::fs::read(f.path()).unwrap(), b"ok\n");
        assert!(format!("{s:?}").contains("interrupts: 15"));
    }

    #[test]
    fn a_log_keeps_its_end_however_much_is_printed() {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), "an earlier run's\n").unwrap();
        let mut log = Log::open(f.path()).unwrap();
        let line = |i: u32| format!("line {i:0>58}\n");
        let size = || f.as_file().metadata().unwrap().len();
        let mut largest = 0;
        for i in 0..200_000 {
            log.write_all(line(i).as_bytes()).unwrap();
            largest = largest.max(size());
        }
        log.flush().unwrap();
        assert!((LARGEST..LARGEST + 64).contains(&largest), "{largest}");
        let all = std::fs::read_to_string(f.path()).unwrap();
        assert!(all.len() as u64 >= KEPT && all.ends_with(&(line(199_998) + &line(199_999))));
        // Opened again it goes on.
        drop(log);
        Log::open(f.path()).unwrap().write_all(b"more\n").unwrap();
        assert_eq!(size(), all.len() as u64 + 5);
    }
}
