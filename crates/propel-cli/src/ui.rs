//! Terminal output: whether stdout and stderr get colour (a TTY, `NO_COLOR`, `CLICOLOR_FORCE`,
//! `TERM=dumb`), the palette every command paints with, aligned tables, human durations, and the
//! live progress [`Spinner`].
//!
//! Everything here is pure over a [`Style`] (`color: bool`) or an injected writer, so the same
//! formatting is tested with and without ANSI codes. With colour off, no escape code is ever
//! written.

use std::fmt::Display;
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What the terminals behind stdout and stderr can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Term {
    /// Colour on stdout.
    pub color_out: bool,
    /// Colour on stderr.
    pub color_err: bool,
    /// stderr is an interactive terminal: progress is redrawn in place.
    pub live_err: bool,
    /// stderr's width in columns (a redrawn line never wraps).
    pub width: u16,
}

impl Default for Term {
    fn default() -> Term {
        Term::plain()
    }
}

/// The width assumed when the terminal doesn't say.
pub const DEFAULT_WIDTH: u16 = 80;

impl Term {
    /// No colour, no live progress: pipes, files and tests.
    pub const fn plain() -> Term {
        Term {
            color_out: false,
            color_err: false,
            live_err: false,
            width: DEFAULT_WIDTH,
        }
    }

    /// The real stdout and stderr, and the environment.
    pub fn detect() -> Term {
        use std::io::IsTerminal;
        let env = |k: &str| std::env::var(k).ok();
        // A Windows console shows escapes only once asked to (a terminal that can't is plain).
        let vt = |tty: bool, which| tty && console::enable_vt(which);
        Term::decide(
            vt(std::io::stdout().is_terminal(), console::Stream::Out),
            vt(std::io::stderr().is_terminal(), console::Stream::Err),
            &Env {
                no_color: env("NO_COLOR"),
                clicolor_force: env("CLICOLOR_FORCE"),
                term: env("TERM"),
            },
            stderr_width(),
        )
    }

    /// The decision, from facts: colour on a TTY unless `NO_COLOR` (non-empty) or `TERM=dumb`;
    /// `CLICOLOR_FORCE` (non-empty, not `0`) forces it anywhere. Live progress needs a TTY that
    /// isn't dumb (forcing colour never animates a log file).
    pub fn decide(out_tty: bool, err_tty: bool, env: &Env, width: Option<u16>) -> Term {
        let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.is_empty());
        let force = set(&env.clicolor_force) && env.clicolor_force.as_deref() != Some("0");
        let dumb = env.term.as_deref() == Some("dumb");
        let off = set(&env.no_color) || dumb;
        let color = |tty: bool| force || (tty && !off);
        Term {
            color_out: color(out_tty),
            color_err: color(err_tty),
            live_err: err_tty && !dumb,
            width: width.filter(|w| *w >= 20).unwrap_or(DEFAULT_WIDTH),
        }
    }

    /// The style for stdout.
    pub fn out(self) -> Style {
        Style {
            color: self.color_out,
        }
    }

    /// The style for stderr.
    pub fn err(self) -> Style {
        Style {
            color: self.color_err,
        }
    }
}

/// The environment variables [`Term::decide`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Env {
    pub no_color: Option<String>,
    pub clicolor_force: Option<String>,
    pub term: Option<String>,
}

/// The Windows console: escape sequences are processed only once
/// `ENABLE_VIRTUAL_TERMINAL_PROCESSING` is set (Windows 10+; Windows Terminal sets it already).
/// Elsewhere every terminal takes them.
mod console {
    #[derive(Debug, Clone, Copy)]
    pub enum Stream {
        Out,
        Err,
    }

    /// Turns escape processing on for `s`: whether the console now takes escapes.
    #[cfg(windows)]
    pub fn enable_vt(s: Stream) -> bool {
        type Handle = *mut core::ffi::c_void;
        const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
        const STD_ERROR_HANDLE: u32 = -12i32 as u32;
        const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(which: u32) -> Handle;
            fn GetConsoleMode(h: Handle, mode: *mut u32) -> i32;
            fn SetConsoleMode(h: Handle, mode: u32) -> i32;
        }
        let which = match s {
            Stream::Out => STD_OUTPUT_HANDLE,
            Stream::Err => STD_ERROR_HANDLE,
        };
        // SAFETY: plain console calls on this process's own standard handle; `mode` outlives
        // the call that writes it.
        unsafe {
            let h = GetStdHandle(which);
            let mut mode = 0u32;
            if h.is_null() || GetConsoleMode(h, &raw mut mode) == 0 {
                return false;
            }
            mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0
                || SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
        }
    }

    #[cfg(not(windows))]
    pub fn enable_vt(_: Stream) -> bool {
        true
    }
}

/// stderr's column count, when it is a terminal that says (not asked on Windows: the default
/// width serves).
#[cfg(not(unix))]
fn stderr_width() -> Option<u16> {
    None
}

/// stderr's column count (`TIOCGWINSZ`), when it is a terminal that says.
#[cfg(unix)]
fn stderr_width() -> Option<u16> {
    // SAFETY: TIOCGWINSZ writes one `winsize` into `ws`, which outlives the call.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut ws) };
    (r == 0 && ws.ws_col > 0).then_some(ws.ws_col)
}

/// The palette.
pub mod code {
    /// Brand accent: addresses, hints, the spinner.
    pub const ACCENT: &str = "38;5;105";
    /// Success marks and timings.
    pub const OK: &str = "1;32";
    /// Names and primary values.
    pub const STRONG: &str = "1;97";
    /// Labels, metadata, secondary text.
    pub const DIM: &str = "2";
    pub const ERROR: &str = "1;31";
    pub const WARN: &str = "33";
}

/// How a piece of text is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paint {
    Plain,
    Accent,
    Ok,
    Strong,
    Dim,
    Error,
    Warn,
}

impl Paint {
    fn code(self) -> Option<&'static str> {
        match self {
            Paint::Plain => None,
            Paint::Accent => Some(code::ACCENT),
            Paint::Ok => Some(code::OK),
            Paint::Strong => Some(code::STRONG),
            Paint::Dim => Some(code::DIM),
            Paint::Error => Some(code::ERROR),
            Paint::Warn => Some(code::WARN),
        }
    }
}

/// Paints text when colour is on; otherwise returns it unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub color: bool,
}

impl Style {
    pub const PLAIN: Style = Style { color: false };

    pub fn paint(self, p: Paint, s: impl Display) -> String {
        match p.code() {
            Some(c) if self.color => format!("\x1b[{c}m{s}\x1b[0m"),
            _ => s.to_string(),
        }
    }

    pub fn accent(self, s: impl Display) -> String {
        self.paint(Paint::Accent, s)
    }

    pub fn ok(self, s: impl Display) -> String {
        self.paint(Paint::Ok, s)
    }

    pub fn strong(self, s: impl Display) -> String {
        self.paint(Paint::Strong, s)
    }

    pub fn dim(self, s: impl Display) -> String {
        self.paint(Paint::Dim, s)
    }

    pub fn error(self, s: impl Display) -> String {
        self.paint(Paint::Error, s)
    }

    pub fn warn(self, s: impl Display) -> String {
        self.paint(Paint::Warn, s)
    }

    /// `s` padded to `width` columns, then painted (padding never counts escape codes).
    pub fn pad(self, p: Paint, s: &str, width: usize) -> String {
        let fill = width.saturating_sub(cols(s));
        format!("{}{}", self.paint(p, s), " ".repeat(fill))
    }

    /// A row of `label: command` hints, labels dim and commands in the accent colour.
    pub fn hints(self, items: &[(&str, &str)]) -> String {
        let v: Vec<String> = items
            .iter()
            .map(|(k, c)| format!("{} {}", self.dim(format!("{k}:")), self.accent(c)))
            .collect();
        format!("  {}", v.join("   "))
    }
}

/// Display columns of plain text (one per char: the CLI prints no wide characters).
pub fn cols(s: &str) -> usize {
    s.chars().count()
}

/// `s` cut to `max` columns, ending in `…` when cut.
pub fn truncate(s: &str, max: usize) -> String {
    if cols(s) <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// One table cell: its text and paint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub text: String,
    pub paint: Paint,
}

impl Cell {
    pub fn new(text: impl Into<String>, paint: Paint) -> Cell {
        Cell {
            text: text.into(),
            paint,
        }
    }

    pub fn plain(text: impl Into<String>) -> Cell {
        Cell::new(text, Paint::Plain)
    }
}

/// Under what is on 4 KiB pages where the daemon's servers are on 2 MiB ones, for `why`.
pub fn in_small_pages(why: &str, s: Style) -> String {
    format!("  {} {}", s.warn("in 4 KiB pages, which is slower:"), s.dim(why))
}

/// Columns aligned on their widest cell, two spaces apart; the header dim, the last column
/// unpadded (no trailing blanks).
pub fn table(style: Style, header: &[&str], rows: &[Vec<Cell>]) -> Vec<String> {
    let n = header.len();
    let mut w: Vec<usize> = header.iter().map(|h| cols(h)).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(n) {
            w[i] = w[i].max(cols(&c.text));
        }
    }
    let render = |cells: Vec<(&str, Paint)>| {
        let last = cells.len().saturating_sub(1);
        cells
            .into_iter()
            .enumerate()
            .map(|(i, (t, p))| {
                if i == last {
                    style.paint(p, t)
                } else {
                    style.pad(p, t, w[i])
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    let mut out = vec![render(header.iter().map(|h| (*h, Paint::Dim)).collect())];
    out.extend(
        rows.iter()
            .map(|r| render(r.iter().take(n).map(|c| (c.text.as_str(), c.paint)).collect())),
    );
    out
}

/// A duration for humans, to a tenth of a second: `0.8s`, `14.1s`, `2m 05s`.
pub fn elapsed(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 60.0 {
        format!("{s:.1}s")
    } else {
        let whole = d.as_secs();
        format!("{}m {:02}s", whole / 60, whole % 60)
    }
}

/// Milliseconds for humans: `74 ms`.
pub fn ms(v: f64) -> String {
    format!("{v:.0} ms")
}

/// A span in seconds, in its largest whole unit: `14s`, `2m`, `5h`, `7d`.
pub fn span(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

/// How long ago `then` was (`14s`, `2m`, `1h`); `–` when it doesn't parse or is in the future
/// by more than a clock skew.
pub fn since(then: &str, now: jiff::Timestamp) -> String {
    then.parse()
        .ok()
        .and_then(|t| ago(t, now))
        .unwrap_or_else(|| "–".to_owned())
}

/// How long ago `then` was (`14s`, `2m`, `1h`); `None` when it is in the future by more than a
/// clock skew.
pub fn ago(then: jiff::Timestamp, now: jiff::Timestamp) -> Option<String> {
    let secs = now.as_second() - then.as_second();
    (secs >= -5).then(|| span(secs))
}

/// A timestamp to the minute, as tables show it: `2026-12-16 14:02` (UTC).
pub fn stamp(t: jiff::Timestamp) -> String {
    t.strftime("%Y-%m-%d %H:%M").to_string()
}

/// How long until `when`: `7d`, `5h`, or `expired`.
pub fn until(when: jiff::Timestamp, now: jiff::Timestamp) -> String {
    let left = when.as_second() - now.as_second();
    if left <= 0 {
        "expired".to_owned()
    } else {
        span(left)
    }
}

// ---- spinner ---------------------------------------------------------------------------------

/// The spinner's frames.
pub const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// How often a live spinner redraws.
pub const TICK: Duration = Duration::from_millis(80);

const CLEAR_LINE: &str = "\r\x1b[2K";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";

/// Progress on stderr: a phase (`resolve`, `Starting the propel distro`), a detail, and the time spent.
///
/// - **Live** (stderr is a terminal): a thread redraws one line every [`TICK`] — a braille frame,
///   the phase, the detail and a running timer — and [`Spinner::finish_phase`] collapses it into
///   a permanent `✓ phase  detail  elapsed`. The line is cleared and the cursor shown again when
///   the spinner is cleared or dropped, on success and error alike (and on SIGINT/SIGTERM).
/// - **Plain** (a pipe, a CI log): one line per change of phase or detail, nothing redrawn.
/// - **Off** (`--quiet`, `--json`): nothing.
pub struct Spinner<'a> {
    sink: Sink<'a>,
    phase: Option<String>,
    detail: String,
    phase_start: Instant,
    start: Instant,
    layout: Layout,
    style: Style,
}

/// Column widths of finished-phase lines, so a build's phases line up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Layout {
    pub phase: usize,
    pub detail: usize,
}

enum Sink<'a> {
    Off,
    Plain(&'a mut dyn Write),
    Live(Box<Live>),
}

impl std::fmt::Debug for Spinner<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = match &self.sink {
            Sink::Off => "off",
            Sink::Plain(_) => "plain",
            Sink::Live(_) => "live",
        };
        f.debug_struct("Spinner")
            .field("mode", &mode)
            .field("phase", &self.phase)
            .field("detail", &self.detail)
            .finish_non_exhaustive()
    }
}

struct Live {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    signals: Option<SignalGuard>,
}

struct Shared {
    frame: Mutex<Frame>,
    wake: Condvar,
}

/// What the ticking thread draws, and where.
struct Frame {
    out: Box<dyn Write + Send>,
    style: Style,
    width: usize,
    label: Option<String>,
    detail: String,
    since: Instant,
    /// Nothing is drawn before this (a fast operation never flashes a spinner).
    show_after: Instant,
    tick: usize,
    /// A spinner line is on screen.
    drawn: bool,
    cursor_hidden: bool,
    stop: bool,
}

impl Frame {
    fn erase(&mut self) {
        if self.drawn {
            let _ = self.out.write_all(CLEAR_LINE.as_bytes());
            self.drawn = false;
        }
    }

    fn draw(&mut self) {
        let Some(label) = &self.label else {
            self.erase();
            let _ = self.out.flush();
            return;
        };
        if Instant::now() < self.show_after {
            return;
        }
        let s = self.style;
        let frame = FRAMES[self.tick % FRAMES.len()];
        let time = elapsed(self.since.elapsed());
        // frame + space + label + 2 + detail + 2 + time must fit.
        let room = self.width.saturating_sub(cols(label) + cols(&time) + 7);
        let detail = truncate(&self.detail, room);
        let mut line = format!("{CLEAR_LINE}{} {}", s.accent(frame), s.strong(label));
        if !detail.is_empty() {
            line.push_str(&format!("  {}", s.dim(detail)));
        }
        line.push_str(&format!("  {}", s.dim(time)));
        if !self.cursor_hidden {
            line.insert_str(0, HIDE_CURSOR);
            self.cursor_hidden = true;
        }
        let _ = self.out.write_all(line.as_bytes());
        let _ = self.out.flush();
        self.drawn = true;
        self.tick += 1;
    }

    /// A permanent line, above where the spinner redraws.
    fn line(&mut self, s: &str) {
        self.erase();
        let _ = writeln!(self.out, "{s}");
        self.draw();
        let _ = self.out.flush();
    }

    fn teardown(&mut self) {
        self.erase();
        if self.cursor_hidden {
            let _ = self.out.write_all(SHOW_CURSOR.as_bytes());
            self.cursor_hidden = false;
        }
        let _ = self.out.flush();
    }
}

fn lock(s: &Shared) -> MutexGuard<'_, Frame> {
    s.frame.lock().unwrap_or_else(|p| p.into_inner())
}

impl<'a> Spinner<'a> {
    /// The spinner a command shows on stderr: live on a terminal, plain lines into `err`
    /// otherwise, nothing when `silent` (`--quiet`, `--json`).
    pub fn new(term: Term, silent: bool, err: &'a mut dyn Write) -> Spinner<'a> {
        Spinner::with_delay(term, silent, err, Duration::ZERO)
    }

    /// [`Spinner::new`] whose live line appears only after `delay`: an operation that is
    /// usually fast (a 70 ms restore) shows nothing unless it turns out slow.
    pub fn with_delay(term: Term, silent: bool, err: &'a mut dyn Write, delay: Duration) -> Spinner<'a> {
        let style = term.err();
        if silent {
            return Spinner::from_sink(Sink::Off, style);
        }
        if term.live_err {
            return Spinner::transient(term, false, delay);
        }
        Spinner::from_sink(Sink::Plain(err), style)
    }

    /// A spinner only a terminal sees: live after `delay` when stderr is one, otherwise off
    /// (a fast command's plain output stays exactly its result).
    pub fn transient(term: Term, silent: bool, delay: Duration) -> Spinner<'a> {
        if silent || !term.live_err {
            return Spinner::from_sink(Sink::Off, term.err());
        }
        let mut s = Spinner::live(Box::new(std::io::stderr()), term, TICK, delay);
        if let Sink::Live(l) = &mut s.sink {
            l.signals = SignalGuard::install();
        }
        s
    }

    /// A live spinner drawing into `out` every `tick` (tests inject a buffer).
    pub fn live(out: Box<dyn Write + Send>, term: Term, tick: Duration, delay: Duration) -> Spinner<'a> {
        let now = Instant::now();
        let shared = Arc::new(Shared {
            frame: Mutex::new(Frame {
                out,
                style: term.err(),
                width: usize::from(term.width.max(20)) - 1,
                label: None,
                detail: String::new(),
                since: now,
                show_after: now + delay,
                tick: 0,
                drawn: false,
                cursor_hidden: false,
                stop: false,
            }),
            wake: Condvar::new(),
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("spinner".into())
            .spawn(move || {
                let mut f = lock(&s);
                while !f.stop {
                    f.draw();
                    f = s
                        .wake
                        .wait_timeout(f, tick)
                        .map(|(g, _)| g)
                        .unwrap_or_else(|p| p.into_inner().0);
                }
            })
            .ok();
        Spinner::from_sink(
            Sink::Live(Box::new(Live {
                shared,
                thread,
                signals: None,
            })),
            term.err(),
        )
    }

    fn from_sink(sink: Sink<'a>, style: Style) -> Spinner<'a> {
        let now = Instant::now();
        Spinner {
            sink,
            phase: None,
            detail: String::new(),
            phase_start: now,
            start: now,
            layout: Layout::default(),
            style,
        }
    }

    /// Aligns finished-phase lines on these widths.
    #[must_use]
    pub fn layout(mut self, layout: Layout) -> Spinner<'a> {
        self.layout = layout;
        self
    }

    /// Since the spinner was made.
    pub fn total(&self) -> Duration {
        self.start.elapsed()
    }

    /// The current phase, if one is running.
    pub fn phase(&self) -> Option<&str> {
        self.phase.as_deref()
    }

    /// Whether this spinner redraws a live line.
    pub fn is_live(&self) -> bool {
        matches!(self.sink, Sink::Live(_))
    }

    /// Starts phase `phase` (a trailing `…` is dropped) with `detail`, restarting its timer.
    pub fn set_phase(&mut self, phase: &str, detail: &str) {
        let phase = phase.trim_end_matches('…').trim_end().to_owned();
        let changed = self.phase.as_deref() != Some(phase.as_str()) || self.detail != detail;
        self.phase = Some(phase);
        self.detail = detail.to_owned();
        self.phase_start = Instant::now();
        if changed {
            self.show();
        }
    }

    /// Replaces the current phase's detail.
    pub fn set_detail(&mut self, detail: &str) {
        if self.detail == detail {
            return;
        }
        self.detail = detail.to_owned();
        self.show();
    }

    /// Moves to `phase`: the same phase only updates its detail; another one finishes the
    /// current phase first.
    pub fn advance(&mut self, phase: &str, detail: &str) {
        let p = phase.trim_end_matches('…').trim_end();
        if self.phase.as_deref() == Some(p) {
            self.set_detail(detail);
        } else {
            self.finish_phase(None);
            self.set_phase(phase, detail);
        }
    }

    /// One step of a `say`-style progress callback: a `✓ …` or `warning: …` message is printed
    /// as it is; anything else becomes the next phase.
    pub fn step(&mut self, msg: &str) {
        if let Some(rest) = msg.strip_prefix("✓ ") {
            self.finish_phase(None);
            let s = self.style;
            self.println(&format!("{} {rest}", s.ok("✓")));
        } else if let Some(rest) = msg.strip_prefix("warning: ") {
            let s = self.style;
            self.println(&format!("{} {rest}", s.warn("warning:")));
        } else {
            self.advance(msg, "");
        }
    }

    /// Ends the current phase. Live: `✓ phase  detail  elapsed` replaces the spinner line
    /// (`detail` replaces the phase's own). Plain and off: nothing more is printed.
    pub fn finish_phase(&mut self, detail: Option<&str>) {
        let Some(phase) = self.phase.take() else {
            return;
        };
        let detail = detail.map_or_else(|| std::mem::take(&mut self.detail), str::to_owned);
        self.detail.clear();
        if let Sink::Live(l) = &self.sink {
            let line = finished_line(
                self.style,
                &phase,
                &detail,
                self.phase_start.elapsed(),
                self.layout,
            );
            let mut f = lock(&l.shared);
            f.label = None;
            f.line(&line);
        }
    }

    /// Ends the current phase as the one that failed. Live: `✗ phase  detail  elapsed` stays
    /// above the error, so a cleared spinner line never hides where it stopped (plain output
    /// already printed the phase as it started).
    pub fn fail_phase(&mut self) {
        let Some(phase) = self.phase.take() else {
            return;
        };
        let detail = std::mem::take(&mut self.detail);
        if let Sink::Live(l) = &self.sink {
            let line = marked_line(
                self.style,
                &self.style.error("✗"),
                &phase,
                &detail,
                self.phase_start.elapsed(),
                self.layout,
            );
            let mut f = lock(&l.shared);
            f.label = None;
            f.line(&line);
        }
    }

    /// A permanent line on stderr (above a live spinner, which carries on).
    pub fn println(&mut self, s: &str) {
        match &mut self.sink {
            Sink::Off => {}
            Sink::Plain(w) => {
                let _ = writeln!(w, "{s}");
            }
            Sink::Live(l) => lock(&l.shared).line(s),
        }
    }

    /// Shows the current phase and detail: the live line, or a plain line.
    fn show(&mut self) {
        let Some(phase) = &self.phase else { return };
        match &mut self.sink {
            Sink::Off => {}
            Sink::Plain(w) => {
                let _ = writeln!(w, "{}", plain_line(phase, &self.detail));
            }
            Sink::Live(l) => {
                let mut f = lock(&l.shared);
                f.label = Some(phase.clone());
                f.detail.clone_from(&self.detail);
                f.since = self.phase_start;
                f.draw();
                l.shared.wake.notify_all();
            }
        }
    }

    /// Stops the spinner: the live line is erased and the cursor shown again. Idempotent; drop
    /// does it too.
    pub fn clear(&mut self) {
        if let Sink::Live(l) = &mut self.sink {
            lock(&l.shared).stop = true;
            l.shared.wake.notify_all();
            if let Some(t) = l.thread.take() {
                let _ = t.join();
            }
            lock(&l.shared).teardown();
            l.signals.take();
        }
        self.phase = None;
    }
}

impl Drop for Spinner<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A plain (non-live) progress line: `[phase] detail` for a one-word phase (a build's), else
/// `· Phase (detail)…`, or `· Phase…` without a detail.
pub fn plain_line(phase: &str, detail: &str) -> String {
    if detail.is_empty() {
        format!("· {phase}…")
    } else if phase.contains(' ') {
        format!("· {phase} ({detail})…")
    } else {
        format!("[{phase}] {detail}")
    }
}

/// A finished phase: `✓ phase  detail  elapsed`, columns padded to `layout`.
pub fn finished_line(s: Style, phase: &str, detail: &str, took: Duration, layout: Layout) -> String {
    marked_line(s, &s.ok("✓"), phase, detail, took, layout)
}

/// A phase's line behind `mark` (`✓`, or `✗` for the one that failed).
fn marked_line(s: Style, mark: &str, phase: &str, detail: &str, took: Duration, layout: Layout) -> String {
    let mut line = format!("{mark} {}", s.pad(Paint::Strong, phase, layout.phase));
    let detail = if layout.detail > 0 {
        truncate(detail, layout.detail)
    } else {
        detail.to_owned()
    };
    if !detail.is_empty() || layout.detail > 0 {
        line.push_str("  ");
        line.push_str(&s.pad(Paint::Plain, &detail, layout.detail));
    }
    line.push_str(&format!("  {}", s.ok(elapsed(took))));
    line
}

// ---- the cursor on SIGINT/SIGTERM ------------------------------------------------------------

/// On Windows a Ctrl-C ends the process as before; the console keeps its own cursor state.
#[cfg(not(unix))]
#[derive(Debug)]
struct SignalGuard;

#[cfg(not(unix))]
impl SignalGuard {
    fn install() -> Option<SignalGuard> {
        None
    }
}

/// While a live spinner runs, SIGINT and SIGTERM first show the cursor and erase the line (so a
/// Ctrl-C never leaves a hidden cursor behind), then die by the signal as before.
#[cfg(unix)]
struct SignalGuard {
    old: [(libc::c_int, libc::sigaction); 2],
}

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    const RESTORE: &[u8] = b"\r\x1b[2K\x1b[?25h";
    // SAFETY: write(2), signal(2) and raise(3) are async-signal-safe; RESTORE is static.
    unsafe {
        libc::write(libc::STDERR_FILENO, RESTORE.as_ptr().cast(), RESTORE.len());
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

#[cfg(unix)]
impl SignalGuard {
    fn install() -> Option<SignalGuard> {
        let mut old = [(libc::SIGINT, unsafe_zeroed()), (libc::SIGTERM, unsafe_zeroed())];
        for (sig, prev) in &mut old {
            // SAFETY: a zeroed sigaction with a valid handler and an empty mask is valid input;
            // `prev` receives the previous disposition.
            let r = unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(*sig, &sa, prev)
            };
            if r != 0 {
                return None;
            }
        }
        Some(SignalGuard { old })
    }
}

#[cfg(unix)]
fn unsafe_zeroed() -> libc::sigaction {
    // SAFETY: sigaction is plain old data; all-zero is a valid (default) value.
    unsafe { std::mem::zeroed() }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (sig, prev) in &self.old {
            // SAFETY: restores the disposition sigaction(2) returned at install.
            unsafe {
                libc::sigaction(*sig, prev, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(test)]
mod tests;
