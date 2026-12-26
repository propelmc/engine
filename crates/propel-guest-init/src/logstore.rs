//! The Paper log: the JVM's stdout+stderr, appended to `/run/paper.out` with monotonic byte
//! offsets (spec §4.2 step 6).
//!
//! Only complete lines reach the file, so every offset the store hands out (`end`, `next`) is a
//! line boundary: `console` can return "the offset before my write" and the host streams from
//! exactly there. A line longer than [`MAX_LINE`] is split. At `rotate_at` bytes the file is
//! renamed to `paper.out.1` (replacing the previous one) and a new one starts at the same
//! offset, so offsets never go backwards and at most two segments exist.
//!
//! Lines are written with `pwrite` at the segment's committed length, so a short write (a full
//! `/run`) is cut off again and never shifts an offset. Readers copy out a descriptor under the
//! lock and read outside it: committed bytes never change, so a slow reader never stalls the
//! JVM's output pump.

use crate::disk::Disk;
use propel_proto::control::{LOGS_MAX_BYTES, LogLine, REPLY_BUDGET, encoded_len};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Spec §4.2: rotate at 64 MiB.
pub const ROTATE_AT: u64 = 64 << 20;
/// Rotation of the in-memory store init falls back to when `/run` is unusable.
pub const MEMORY_ROTATE_AT: u64 = 1 << 20;
/// A line is split once it reaches this many bytes without a newline.
pub const MAX_LINE: usize = 64 << 10;
/// `logs.max_bytes` is clamped into this range (raw bytes): one maximal line always fits.
/// A page is also cut once its lines would encode past [`REPLY_BUDGET`].
pub const MIN_READ: u64 = MAX_LINE as u64 + 1;
pub const MAX_READ: u64 = LOGS_MAX_BYTES;

#[derive(Debug)]
enum Backing {
    File(Arc<File>),
    Memory(Vec<u8>),
}

#[derive(Debug)]
struct Segment {
    base: u64,
    len: u64,
    backing: Backing,
}

#[derive(Debug)]
struct Inner {
    /// `None` for the in-memory store.
    path: Option<PathBuf>,
    rotate_at: u64,
    cur: Segment,
    prev: Option<Segment>,
    partial: Vec<u8>,
    scratch: Vec<u8>,
    closed: bool,
    disk: Option<Arc<Disk>>,
}

#[derive(Debug)]
pub struct LogStore {
    inner: Mutex<Inner>,
    cond: Condvar,
}

fn rotated(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".1");
    PathBuf::from(s)
}

fn open_log(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

/// What a read copies out under the lock.
enum Source {
    File(Arc<File>, u64),
    Bytes(Vec<u8>),
}

impl Inner {
    fn end(&self) -> u64 {
        self.cur.base + self.cur.len
    }

    fn rotate(&mut self) -> io::Result<()> {
        let backing = match &self.path {
            None => Backing::Memory(Vec::new()),
            Some(path) => {
                let old = rotated(path);
                std::fs::rename(path, &old)?;
                match open_log(path) {
                    Ok(f) => Backing::File(Arc::new(f)),
                    Err(e) => {
                        // Keep writing the current segment under its own name.
                        let _ = std::fs::rename(&old, path);
                        return Err(e);
                    }
                }
            }
        };
        let base = self.end();
        self.prev = Some(std::mem::replace(
            &mut self.cur,
            Segment {
                base,
                len: 0,
                backing,
            },
        ));
        Ok(())
    }

    /// Writes the held partial line plus `tail` as one line. A failed rotation is reported, but
    /// the line still lands in the current segment.
    fn commit(&mut self, tail: &[u8]) -> io::Result<()> {
        let rotation = if self.cur.len >= self.rotate_at {
            self.rotate()
        } else {
            Ok(())
        };
        self.scratch.clear();
        self.scratch.extend_from_slice(&self.partial);
        self.scratch.extend_from_slice(tail);
        self.scratch.push(b'\n');
        self.partial.clear();
        // Before anybody can read it: whoever reads that a save is done knows what was lost in it.
        if let Some(disk) = &self.disk {
            disk.logged(&String::from_utf8_lossy(&self.scratch));
        }
        match &mut self.cur.backing {
            Backing::File(f) => {
                if let Err(e) = f.write_all_at(&self.scratch, self.cur.len) {
                    let _ = f.set_len(self.cur.len);
                    return Err(e);
                }
            }
            Backing::Memory(v) => v.extend_from_slice(&self.scratch),
        }
        self.cur.len += self.scratch.len() as u64;
        rotation
    }

    fn segment_for(&self, from: u64) -> &Segment {
        match &self.prev {
            Some(p) if from < self.cur.base => p,
            _ => &self.cur,
        }
    }

    fn earliest(&self) -> u64 {
        self.prev.as_ref().map_or(self.cur.base, |p| p.base)
    }
}

impl LogStore {
    fn with(path: Option<PathBuf>, backing: Backing, rotate_at: u64) -> LogStore {
        LogStore {
            inner: Mutex::new(Inner {
                path,
                rotate_at: rotate_at.max(1),
                cur: Segment {
                    base: 0,
                    len: 0,
                    backing,
                },
                prev: None,
                partial: Vec::new(),
                scratch: Vec::new(),
                closed: false,
                disk: None,
            }),
            cond: Condvar::new(),
        }
    }

    /// Creates (truncating) the log at `path`.
    pub fn create(path: &Path, rotate_at: u64) -> io::Result<LogStore> {
        let file = open_log(path)?;
        let _ = std::fs::remove_file(rotated(path));
        Ok(Self::with(
            Some(path.to_path_buf()),
            Backing::File(Arc::new(file)),
            rotate_at,
        ))
    }

    /// A store in RAM, for when the log file can't be created: the boot errors stay readable
    /// over the control channel.
    pub fn in_memory(rotate_at: u64) -> LogStore {
        Self::with(None, Backing::Memory(Vec::new()), rotate_at)
    }

    /// Each line is `disk`'s to look at from here on.
    pub fn tell(&self, disk: Arc<Disk>) {
        self.lock().disk = Some(disk);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock aborts (panic=abort in the guest profile); in tests the
        // data is still consistent line-wise, so keep serving.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Appends raw output; complete lines are written, the remainder is held back.
    pub fn append(&self, bytes: &[u8]) -> io::Result<()> {
        let mut g = self.lock();
        let mut rest = bytes;
        let mut wrote = false;
        let mut result = Ok(());
        while !rest.is_empty() {
            let room = MAX_LINE - g.partial.len();
            // A newline right after `room` bytes still ends a line of exactly MAX_LINE.
            let (cut, skip) = match rest.iter().take(room + 1).position(|&b| b == b'\n') {
                Some(i) => (i, 1),
                None if rest.len() > room => (room, 0),
                None => {
                    g.partial.extend_from_slice(rest);
                    break;
                }
            };
            result = result.and(g.commit(&rest[..cut]));
            rest = &rest[cut + skip..];
            wrote = true;
        }
        drop(g);
        if wrote {
            self.cond.notify_all();
        }
        result
    }

    /// Appends one whole line (init's own messages).
    pub fn line(&self, text: &str) -> io::Result<()> {
        let mut s = text.replace('\n', " ");
        s.push('\n');
        self.append(s.as_bytes())
    }

    /// The writer is gone (the JVM's pipe hit EOF): flush the partial line and wake followers.
    pub fn close(&self) {
        let mut g = self.lock();
        if !g.partial.is_empty() {
            let _ = g.commit(&[]);
        }
        g.closed = true;
        drop(g);
        self.cond.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// The offset one past the last complete line.
    pub fn end(&self) -> u64 {
        self.lock().end()
    }

    /// Complete lines from `from`: at most `max_bytes` of them (clamped to
    /// `MIN_READ..=MAX_READ`), and never more than encode in [`REPLY_BUDGET`] (always at least
    /// one). An offset before the oldest kept segment starts there; one past the end reads
    /// nothing. `next` is where the following read continues.
    pub fn read(&self, from: u64, max_bytes: u64) -> io::Result<(Vec<LogLine>, u64)> {
        let (from, src, want) = {
            let g = self.lock();
            let from = from.clamp(g.earliest(), g.end());
            let seg = g.segment_for(from);
            let at = from - seg.base;
            let want = (seg.len - at).min(max_bytes.clamp(MIN_READ, MAX_READ)) as usize;
            let src = match &seg.backing {
                Backing::File(f) => Source::File(f.clone(), at),
                Backing::Memory(v) => Source::Bytes(v[at as usize..at as usize + want].to_vec()),
            };
            (from, src, want)
        };
        let buf = match src {
            Source::File(f, at) => {
                let mut b = vec![0u8; want];
                f.read_exact_at(&mut b, at)?;
                b
            }
            Source::Bytes(b) => b,
        };
        let mut lines = Vec::new();
        let (mut off, mut used) = (0usize, 0usize);
        while let Some(i) = buf[off..].iter().position(|&b| b == b'\n') {
            let raw = &buf[off..off + i];
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let line = LogLine {
                offset: from + off as u64,
                text: String::from_utf8_lossy(raw).into_owned(),
            };
            let cost = encoded_len(&line) + 1;
            if !lines.is_empty() && used + cost > REPLY_BUDGET {
                break;
            }
            used += cost;
            lines.push(line);
            off += i + 1;
        }
        Ok((lines, from + off as u64))
    }

    /// Waits until a line past `offset` exists or the store is closed; `true` if either holds.
    pub fn wait_beyond(&self, offset: u64, timeout: Duration) -> bool {
        let g = self.lock();
        let (g, _) = self
            .cond
            .wait_timeout_while(g, timeout, |i| i.end() <= offset && !i.closed)
            .unwrap_or_else(|e| e.into_inner());
        g.end() > offset || g.closed
    }

    /// Waits, at most [`PUMP_GRACE`], until all that an exited JVM still had to say is here.
    pub fn wait_closed(&self) {
        self.wait_beyond(u64::MAX, PUMP_GRACE);
    }

    /// The last `n` complete lines (fewer if the store holds fewer), oldest first: what the
    /// host's crash report shows once the JVM is gone. Reads at most [`TAIL_BYTES`] back.
    pub fn tail(&self, n: usize) -> Vec<String> {
        let last = self.last(n, 0, TAIL_BYTES);
        last.into_iter().map(|l| l.text).collect()
    }

    /// The last `n` complete lines from offset `since` on, oldest first. Reads at most `back` bytes
    /// back; a line cut by that window is left out.
    pub fn last(&self, n: usize, since: u64, back: u64) -> Vec<LogLine> {
        let (oldest, end) = {
            let g = self.lock();
            (g.earliest().max(since), g.end())
        };
        let from = end.saturating_sub(back).max(oldest);
        // One read stays within a segment: keep reading across a rotation up to `end`.
        let mut lines = Vec::new();
        let mut at = from;
        while at < end {
            match self.read(at, back) {
                Ok((l, next)) if next > at => {
                    lines.extend(l);
                    at = next;
                }
                _ => break,
            }
        }
        if from > oldest && !lines.is_empty() {
            lines.remove(0); // most likely the end of a line that started before `from`
        }
        lines.split_off(lines.len().saturating_sub(n))
    }
}

/// How long an exited JVM's last output may take to get here: the pump closes the store at the pipe's
/// end.
pub(crate) const PUMP_GRACE: Duration = Duration::from_secs(2);

/// How far back [`LogStore::tail`] reads.
pub const TAIL_BYTES: u64 = 16 << 10;

/// Copies `src` into `store` until EOF, then closes the store.
pub fn pump(mut src: impl Read, store: &LogStore) {
    let mut buf = vec![0u8; 16 << 10];
    loop {
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = store.append(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    store.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn store(rotate: u64) -> (tempfile::TempDir, LogStore) {
        let d = tempfile::tempdir().unwrap();
        let s = LogStore::create(&d.path().join("paper.out"), rotate).unwrap();
        (d, s)
    }

    fn texts(lines: &[LogLine]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn only_complete_lines_are_visible_and_offsets_are_line_starts() {
        let (d, s) = store(ROTATE_AT);
        s.append(b"[INFO] one\n[INFO] tw").unwrap();
        assert_eq!(s.end(), 11);
        let (l, next) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["[INFO] one"]);
        assert_eq!((l[0].offset, next), (0, 11));
        s.append(b"o\r\nthree\n").unwrap();
        let (l, next) = s.read(11, u64::MAX).unwrap();
        assert_eq!(texts(&l), ["[INFO] two", "three"]);
        assert_eq!(l[1].offset, 23);
        assert_eq!(next, s.end());
        assert_eq!(
            std::fs::read_to_string(d.path().join("paper.out")).unwrap(),
            "[INFO] one\n[INFO] two\r\nthree\n"
        );
        // Past the end reads nothing and points at the end.
        assert_eq!(s.read(10_000, 0).unwrap(), (vec![], s.end()));
    }

    #[test]
    fn reads_are_bounded_by_max_bytes_but_always_fit_one_line() {
        let (_d, s) = store(ROTATE_AT);
        let long = "x".repeat(MAX_LINE - 1);
        s.line(&long).unwrap();
        s.line("after").unwrap();
        let (l, next) = s.read(0, 1).unwrap();
        assert_eq!(l.len(), 1, "the clamp lets one maximal line through");
        assert_eq!(l[0].text.len(), MAX_LINE - 1);
        assert_eq!(next, MAX_LINE as u64);
        let (l, _) = s.read(next, 1).unwrap();
        assert_eq!(texts(&l), ["after"]);
    }

    #[test]
    fn overlong_lines_are_split_and_close_flushes_the_tail() {
        let (_d, s) = store(ROTATE_AT);
        let mut big = vec![b'a'; MAX_LINE + 10];
        big.extend_from_slice(b"\npartial");
        s.append(&big).unwrap();
        let (l, _) = s.read(0, MAX_READ).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].text.len(), MAX_LINE);
        assert_eq!(l[1].text, "a".repeat(10));
        assert!(!s.is_closed());
        s.close();
        assert!(s.is_closed());
        let (l, _) = s.read(l[1].offset, MAX_READ).unwrap();
        assert_eq!(texts(&l), ["a".repeat(10).as_str(), "partial"]);
        // Split across appends: the held-back partial counts toward the limit.
        let (_d2, s2) = store(ROTATE_AT);
        s2.append(&vec![b'b'; MAX_LINE - 1]).unwrap();
        s2.append(b"bc\n").unwrap();
        let (l, _) = s2.read(0, MAX_READ).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].text.len(), MAX_LINE);
        assert_eq!(l[1].text, "c");
    }

    #[test]
    fn a_line_of_exactly_max_line_bytes_is_one_line() {
        let (_d, s) = store(ROTATE_AT);
        let mut b = vec![b'x'; MAX_LINE];
        b.push(b'\n');
        s.append(&b).unwrap();
        assert_eq!(s.end(), MAX_LINE as u64 + 1);
        let (l, next) = s.read(0, MAX_READ).unwrap();
        assert_eq!((l.len(), l[0].text.len(), next), (1, MAX_LINE, s.end()));
        // Split across appends at the limit: the newline still ends the same line.
        let (_d, s) = store(ROTATE_AT);
        s.append(&b[..MAX_LINE]).unwrap();
        s.append(b"\nnext\n").unwrap();
        let (l, _) = s.read(0, MAX_READ).unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].text, "next");
    }

    #[test]
    fn a_page_never_encodes_past_the_reply_budget() {
        use propel_proto::control::{LogsResult, MAX_LINE_BYTES, Reply};
        let (_d, s) = store(ROTATE_AT);
        // Empty lines and control bytes: the cheapest raw bytes and the most expensive JSON.
        s.append(&vec![b'\n'; 200_000]).unwrap();
        let ctl: Vec<u8> = std::iter::repeat_n([1u8, 1, 1, b'\n'], 50_000)
            .flatten()
            .collect();
        s.append(&ctl).unwrap();
        let (mut at, mut seen) = (0, 0);
        while at < s.end() {
            let (lines, next) = s.read(at, MAX_READ).unwrap();
            assert!(next > at && !lines.is_empty());
            let frame = Reply::ok(
                u64::MAX,
                &LogsResult {
                    lines: lines.clone(),
                    next,
                },
            )
            .encode();
            assert!(frame.len() <= MAX_LINE_BYTES, "{} bytes", frame.len());
            seen += lines.len();
            at = next;
        }
        assert_eq!(seen, 250_000);
    }

    #[test]
    fn the_in_memory_store_reads_rotates_and_closes_like_the_file() {
        let s = LogStore::in_memory(10);
        s.line("boot error").unwrap();
        s.append(b"abc\npart").unwrap();
        let (l, next) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["boot error"]);
        let (l, _) = s.read(next, 0).unwrap();
        assert_eq!((texts(&l), l[0].offset), (vec!["abc"], 11));
        s.close();
        assert!(s.is_closed());
        let (l, _) = s.read(11, 0).unwrap();
        assert_eq!(texts(&l), ["abc", "part"]);
        // A second rotation drops the oldest segment, so RAM stays bounded.
        s.append(b"0123\nz\n").unwrap();
        let (l, _) = s.read(0, 0).unwrap();
        assert_eq!((l[0].offset, l[0].text.as_str()), (11, "abc"));
    }

    /// A write that fills the disk midway (`/run` is a tmpfs shared with the overlay) must not
    /// shift later offsets. `RLIMIT_FSIZE` forces the short write; it applies process-wide, so
    /// the check re-runs this test alone in a fresh process.
    #[test]
    fn a_short_write_never_shifts_an_offset() {
        const ENV: &str = "PROPEL_TEST_LOG_SHORT_WRITE";
        if std::env::var_os(ENV).is_none() {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "logstore::tests::a_short_write_never_shifts_an_offset"])
                .args(["--test-threads", "1", "--nocapture"])
                .env(ENV, "1")
                .status()
                .unwrap();
            assert!(st.success(), "the short-write check failed in the child process");
            return;
        }
        let (d, s) = store(ROTATE_AT);
        s.append(b"first\n").unwrap();
        // SAFETY: plain rlimit/signal calls on this single-test process.
        let old = unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let mut rl: libc::rlimit = std::mem::zeroed();
            libc::getrlimit(libc::RLIMIT_FSIZE, &mut rl);
            let old = rl;
            rl.rlim_cur = 10;
            libc::setrlimit(libc::RLIMIT_FSIZE, &rl);
            old
        };
        assert!(s.append(b"0123456789\n").is_err());
        // SAFETY: restores the soft limit saved above.
        unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &old) };
        s.append(b"second\n").unwrap();
        let (l, next) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["first", "second"]);
        assert_eq!((l[1].offset, next), (6, s.end()));
        assert_eq!(
            std::fs::read_to_string(d.path().join("paper.out")).unwrap(),
            "first\nsecond\n"
        );
    }

    #[test]
    fn line_flattens_newlines_and_invalid_utf8_is_replaced() {
        let (_d, s) = store(ROTATE_AT);
        s.line("init: a\nb").unwrap();
        s.append(b"\xff\xfe ok\n").unwrap();
        let (l, _) = s.read(0, 0).unwrap();
        assert_eq!(l[0].text, "init: a b");
        assert_eq!(l[1].text, "\u{fffd}\u{fffd} ok");
    }

    #[test]
    fn rotation_keeps_offsets_monotonic_and_reads_span_segments() {
        let (d, s) = store(10);
        s.append(b"0123456789\n").unwrap(); // 11 bytes: the next line rotates
        s.append(b"abc\n").unwrap();
        assert!(d.path().join("paper.out.1").exists());
        assert_eq!(
            std::fs::read_to_string(d.path().join("paper.out")).unwrap(),
            "abc\n"
        );
        let (l, next) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["0123456789"]);
        assert_eq!(next, 11, "the old segment's end continues in the new one");
        let (l, next) = s.read(next, 0).unwrap();
        assert_eq!((texts(&l), l[0].offset, next), (vec!["abc"], 11, 15));
        // A third segment drops the first: reads before it start at the oldest kept line.
        s.append(b"0123456789\n").unwrap();
        s.append(b"z\n").unwrap();
        let (l, _) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["abc", "0123456789"]);
        assert_eq!(l[0].offset, 11);
    }

    #[test]
    fn rotation_failure_is_reported() {
        let (d, s) = store(1);
        s.append(b"a\n").unwrap();
        std::fs::remove_dir_all(d.path()).unwrap();
        assert!(s.append(b"b\n").is_err());
    }

    #[test]
    fn wait_beyond_wakes_on_new_lines_and_on_close() {
        let (_d, s) = store(ROTATE_AT);
        let s = Arc::new(s);
        assert!(!s.wait_beyond(0, Duration::from_millis(10)));
        let w = {
            let s = s.clone();
            std::thread::spawn(move || s.wait_beyond(0, Duration::from_secs(10)))
        };
        std::thread::sleep(Duration::from_millis(20));
        s.append(b"x").unwrap(); // a partial line wakes nobody
        std::thread::sleep(Duration::from_millis(20));
        assert!(!w.is_finished());
        s.append(b"\n").unwrap();
        assert!(w.join().unwrap());
        let end = s.end();
        let w = {
            let s = s.clone();
            std::thread::spawn(move || s.wait_beyond(end, Duration::from_secs(10)))
        };
        std::thread::sleep(Duration::from_millis(20));
        s.close();
        assert!(w.join().unwrap());
    }

    #[test]
    fn pump_copies_until_eof_and_closes() {
        let (_d, s) = store(ROTATE_AT);
        pump(&b"hello\nworld"[..], &s);
        assert!(s.is_closed());
        let (l, _) = s.read(0, 0).unwrap();
        assert_eq!(texts(&l), ["hello", "world"]);

        struct Flaky(u8);
        impl Read for Flaky {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => {
                        buf[..3].copy_from_slice(b"ok\n");
                        Ok(3)
                    }
                    _ => Err(io::ErrorKind::BrokenPipe.into()),
                }
            }
        }
        let (_d, s) = store(ROTATE_AT);
        pump(Flaky(0), &s);
        assert!(s.is_closed());
        assert_eq!(texts(&s.read(0, 0).unwrap().0), ["ok"]);
    }

    #[test]
    fn tail_is_the_last_complete_lines_oldest_first() {
        let (_d, s) = store(ROTATE_AT);
        assert!(s.tail(5).is_empty());
        s.append(b"a\nb\nc\npartial").unwrap();
        assert_eq!(s.tail(5), ["a", "b", "c"]);
        assert_eq!(s.tail(2), ["b", "c"]);
        assert!(s.tail(0).is_empty());
    }

    #[test]
    fn tail_reads_a_bounded_window_and_drops_the_line_it_cuts() {
        let (_d, s) = store(ROTATE_AT);
        let long = "x".repeat(usize::try_from(TAIL_BYTES).unwrap());
        s.line(&long).unwrap();
        for i in 0..10 {
            s.line(&format!("line {i}")).unwrap();
        }
        let t = s.tail(100);
        assert_eq!(
            t.first().map(String::as_str),
            Some("line 0"),
            "the cut long line is left out"
        );
        assert_eq!(t.len(), 10);
        assert_eq!(s.tail(3), ["line 7", "line 8", "line 9"]);
    }

    #[test]
    fn tail_reads_across_a_rotation() {
        let s = LogStore::in_memory(10);
        for i in 0..6 {
            s.line(&format!("l{i}")).unwrap();
        }
        let t = s.tail(2);
        assert_eq!(t, ["l4", "l5"]);
    }
}
