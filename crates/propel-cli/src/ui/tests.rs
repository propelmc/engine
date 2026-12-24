use super::*;
use std::sync::{Arc, Mutex};

const C: Style = Style { color: true };
const P: Style = Style::PLAIN;

fn env(no_color: Option<&str>, force: Option<&str>, term: Option<&str>) -> Env {
    Env {
        no_color: no_color.map(str::to_owned),
        clicolor_force: force.map(str::to_owned),
        term: term.map(str::to_owned),
    }
}

#[test]
fn colour_follows_the_tty_no_color_clicolor_force_and_dumb_terminals() {
    let none = env(None, None, Some("xterm-256color"));
    let t = Term::decide(true, true, &none, Some(120));
    assert_eq!(
        t,
        Term {
            color_out: true,
            color_err: true,
            live_err: true,
            width: 120
        }
    );
    // Pipes: no colour, no animation.
    let t = Term::decide(false, false, &none, None);
    assert_eq!(t, Term::plain());
    // Each stream decides for itself.
    let t = Term::decide(false, true, &none, None);
    assert!(!t.color_out && t.color_err && t.live_err);
    // NO_COLOR (non-empty) turns colour off but not the live spinner; empty means unset.
    let t = Term::decide(true, true, &env(Some("1"), None, None), None);
    assert!(!t.color_out && !t.color_err && t.live_err);
    let t = Term::decide(true, true, &env(Some(""), None, None), None);
    assert!(t.color_out);
    // CLICOLOR_FORCE colours even a pipe (and beats NO_COLOR), but never animates one.
    let t = Term::decide(false, false, &env(Some("1"), Some("1"), None), None);
    assert!(t.color_out && t.color_err && !t.live_err);
    for off in ["0", ""] {
        let t = Term::decide(false, false, &env(None, Some(off), None), None);
        assert!(!t.color_out, "CLICOLOR_FORCE={off:?}");
    }
    // TERM=dumb: neither colour nor redrawing.
    let t = Term::decide(true, true, &env(None, None, Some("dumb")), None);
    assert!(!t.color_out && !t.live_err);
    // A width too small to be real falls back.
    assert_eq!(Term::decide(true, true, &none, Some(3)).width, DEFAULT_WIDTH);
    assert_eq!(Term::default(), Term::plain());
    // The styles follow the streams.
    let t = Term::decide(false, true, &none, None);
    assert_eq!((t.out(), t.err()), (P, C));
    // The real terminal: whatever it is, a decision comes back.
    let _ = Term::detect();
}

#[test]
fn the_palette_paints_only_with_colour_on() {
    for (p, code) in [
        (Paint::Accent, code::ACCENT),
        (Paint::Ok, code::OK),
        (Paint::Strong, code::STRONG),
        (Paint::Dim, code::DIM),
        (Paint::Error, code::ERROR),
        (Paint::Warn, code::WARN),
    ] {
        assert_eq!(C.paint(p, "x"), format!("\x1b[{code}mx\x1b[0m"));
        assert_eq!(P.paint(p, "x"), "x");
    }
    assert_eq!(C.paint(Paint::Plain, "x"), "x");
    assert_eq!(C.accent("a"), "\x1b[38;5;105ma\x1b[0m");
    assert_eq!(C.ok("74 ms"), "\x1b[1;32m74 ms\x1b[0m");
    assert_eq!(C.strong("n"), "\x1b[1;97mn\x1b[0m");
    assert_eq!(C.dim("d"), "\x1b[2md\x1b[0m");
    assert_eq!(C.error("e"), "\x1b[1;31me\x1b[0m");
    assert_eq!(C.warn("w"), "\x1b[33mw\x1b[0m");
    for f in [
        Style::accent,
        Style::ok,
        Style::strong,
        Style::dim,
        Style::error,
        Style::warn,
    ] {
        assert_eq!(f(P, "same"), "same");
    }
}

#[test]
fn padding_counts_columns_not_escape_codes() {
    assert_eq!(P.pad(Paint::Strong, "ab", 4), "ab  ");
    assert_eq!(C.pad(Paint::Strong, "ab", 4), "\x1b[1;97mab\x1b[0m  ");
    assert_eq!(P.pad(Paint::Plain, "toolong", 3), "toolong");
    assert_eq!(P.pad(Paint::Plain, "–", 2), "– ", "one column per char");
    assert_eq!(cols("⟳ ✓"), 3);
    assert_eq!(
        P.hints(&[("logs", "propel-engine logs -f"), ("stop", "propel-engine kill")]),
        "  logs: propel-engine logs -f   stop: propel-engine kill"
    );
    assert_eq!(
        C.hints(&[("stop", "propel-engine kill")]),
        "  \x1b[2mstop:\x1b[0m \x1b[38;5;105mpropel-engine kill\x1b[0m"
    );
}

#[test]
fn truncation_ends_in_an_ellipsis() {
    assert_eq!(truncate("abcdef", 6), "abcdef");
    assert_eq!(truncate("abcdef", 4), "abc…");
    assert_eq!(truncate("abcdef", 1), "…");
    assert_eq!(truncate("abcdef", 0), "");
}

#[test]
fn tables_align_on_the_widest_cell_without_trailing_blanks() {
    let rows = vec![
        vec![
            Cell::new("lp-demo-1", Paint::Strong),
            Cell::new("ready", Paint::Ok),
            Cell::plain("2m"),
        ],
        vec![Cell::plain("a"), Cell::plain("starting"), Cell::plain("–")],
    ];
    assert_eq!(
        table(P, &["NAME", "STATE", "UPTIME"], &rows),
        [
            "NAME       STATE     UPTIME",
            "lp-demo-1  ready     2m",
            "a          starting  –",
        ]
    );
    let c = table(
        C,
        &["NAME", "UPTIME"],
        &[vec![Cell::new("x", Paint::Strong), Cell::plain("1s")]],
    );
    assert_eq!(c[0], "\x1b[2mNAME\x1b[0m  \x1b[2mUPTIME\x1b[0m");
    assert_eq!(c[1], "\x1b[1;97mx\x1b[0m     1s");
    // Extra cells beyond the header are ignored; a header alone is one line.
    let extra = table(P, &["A"], &[vec![Cell::plain("1"), Cell::plain("ignored")]]);
    assert_eq!(extra, ["A", "1"]);
    assert_eq!(table(P, &["A", "B"], &[]), ["A  B"]);
}

#[test]
fn durations_read_as_people_say_them() {
    assert_eq!(elapsed(Duration::from_millis(840)), "0.8s");
    assert_eq!(elapsed(Duration::from_millis(14_120)), "14.1s");
    assert_eq!(elapsed(Duration::from_secs(125)), "2m 05s");
    assert_eq!(ms(73.6), "74 ms");
    assert_eq!(span(-3), "0s");
    assert_eq!(span(14), "14s");
    assert_eq!(span(150), "2m");
    assert_eq!(span(3 * 3600 + 5), "3h");
    assert_eq!(span(7 * 86_400 + 1), "7d");
    let now: jiff::Timestamp = "2026-12-11T12:00:00Z".parse().unwrap();
    assert_eq!(since("2026-12-11T11:59:46Z", now), "14s");
    assert_eq!(since("2026-12-11T10:00:00Z", now), "2h");
    assert_eq!(since("2026-12-11T12:00:03Z", now), "0s", "a little clock skew");
    assert_eq!(since("2026-12-11T13:00:00Z", now), "–", "the future");
    assert_eq!(since("garbage", now), "–");
    assert_eq!(until("2026-12-18T12:00:01Z".parse().unwrap(), now), "7d");
    assert_eq!(until("2026-12-11T17:30:00Z".parse().unwrap(), now), "5h");
    assert_eq!(until(now, now), "expired");
}

#[test]
fn finished_and_plain_lines() {
    let took = Duration::from_millis(800);
    assert_eq!(
        finished_line(P, "resolve", "Paper 26.3 #273", took, Layout::default()),
        "✓ resolve  Paper 26.3 #273  0.8s"
    );
    assert_eq!(
        finished_line(P, "boot", "", took, Layout::default()),
        "✓ boot  0.8s"
    );
    let l = Layout { phase: 8, detail: 10 };
    assert_eq!(
        finished_line(P, "bake", "cached", took, l),
        "✓ bake      cached      0.8s"
    );
    assert_eq!(
        finished_line(P, "bake", "a much longer detail", took, l),
        "✓ bake      a much lo…  0.8s"
    );
    assert_eq!(
        finished_line(P, "boot", "", took, l),
        "✓ boot                  0.8s"
    );
    assert_eq!(
        finished_line(C, "boot", "ready", took, Layout::default()),
        "\x1b[1;32m✓\x1b[0m \x1b[1;97mboot\x1b[0m  ready  \x1b[1;32m0.8s\x1b[0m"
    );
    assert_eq!(plain_line("resolve", "resolving"), "[resolve] resolving");
    assert_eq!(plain_line("Starting propel", ""), "· Starting propel…");
    assert_eq!(
        plain_line("Installing assets", "Firecracker"),
        "· Installing assets (Firecracker)…"
    );
}

#[test]
fn a_plain_spinner_prints_one_line_per_change_and_nothing_animated() {
    let mut buf = Vec::new();
    {
        let mut sp = Spinner::new(Term::plain(), false, &mut buf);
        assert!(!sp.is_live());
        assert_eq!(sp.phase(), None);
        sp.set_phase("resolve", "resolving the recipe");
        sp.set_detail("resolving the recipe"); // unchanged: nothing
        sp.set_detail("Paper 26.3 #273");
        sp.advance("resolve", "Paper 26.3 #273"); // same phase, same detail
        sp.advance("bake", "cached image ab12");
        assert_eq!(sp.phase(), Some("bake"));
        sp.finish_phase(Some("cached")); // plain: nothing more
        sp.finish_phase(None); // nothing running: nothing
        sp.step("Starting the propel distro (WSL2, a few seconds)…");
        sp.step("✓ The daemon runs build abc");
        sp.step("warning: the daemon is old");
        sp.println("a permanent line");
        assert!(sp.total() < Duration::from_secs(60));
        assert!(format!("{sp:?}").contains("plain"));
    }
    assert_eq!(
        String::from_utf8(buf).unwrap(),
        "[resolve] resolving the recipe\n\
         [resolve] Paper 26.3 #273\n\
         [bake] cached image ab12\n\
         · Starting the propel distro (WSL2, a few seconds)…\n\
         ✓ The daemon runs build abc\n\
         warning: the daemon is old\n\
         a permanent line\n"
    );
}

#[test]
fn a_silent_spinner_prints_nothing() {
    let mut buf = Vec::new();
    {
        let mut sp = Spinner::new(Term::plain(), true, &mut buf);
        sp.set_phase("resolve", "x");
        sp.step("✓ done");
        sp.println("line");
        sp.finish_phase(None);
        assert!(format!("{sp:?}").contains("off"));
    }
    assert!(buf.is_empty());
    // A transient spinner off a terminal is off too.
    let mut t = Spinner::transient(Term::plain(), false, Duration::ZERO);
    t.set_phase("Spawning", "");
    assert!(!t.is_live());
    let live = Term {
        live_err: true,
        ..Term::plain()
    };
    assert!(
        !Spinner::transient(live, true, Duration::ZERO).is_live(),
        "silent wins"
    );
}

/// A writer the spinner thread and the test share.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Shared {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

fn live_term(color: bool) -> Term {
    Term {
        color_out: color,
        color_err: color,
        live_err: true,
        width: 60,
    }
}

#[test]
fn a_live_spinner_redraws_finishes_phases_and_restores_the_cursor() {
    let w = Shared::default();
    let mut sp = Spinner::live(
        Box::new(w.clone()),
        live_term(false),
        Duration::from_millis(2),
        Duration::ZERO,
    )
    .layout(Layout { phase: 8, detail: 12 });
    assert!(sp.is_live());
    assert!(format!("{sp:?}").contains("live"));
    sp.set_phase("resolve", "resolving the recipe");
    std::thread::sleep(Duration::from_millis(40));
    sp.advance("resolve", "Paper 26.3 #273");
    sp.advance("bake", "cached image");
    sp.println("between");
    sp.finish_phase(Some("cached"));
    sp.step("✓ The daemon runs build abc");
    sp.step("warning: old daemon");
    sp.clear();
    sp.clear(); // idempotent
    let t = w.text();
    // Frames were drawn, each on a cleared line, with a timer; the cursor hidden once.
    assert!(
        t.contains("\r\x1b[2K⠋ resolve  resolving the recipe  0."),
        "{t:?}"
    );
    assert!(FRAMES[1..].iter().any(|f| t.contains(f)), "it animated: {t:?}");
    assert_eq!(t.matches(HIDE_CURSOR).count(), 1, "{t:?}");
    // Phase changes collapse into ✓ lines; the last phase takes the given detail.
    assert!(t.contains("✓ resolve   Paper 26.3 …  0."), "{t:?}");
    assert!(t.contains("✓ bake      cached        0."), "{t:?}");
    assert!(t.contains("between\n"), "{t:?}");
    assert!(t.contains("✓ The daemon runs build abc\n"), "{t:?}");
    assert!(t.contains("warning: old daemon\n"), "{t:?}");
    // It ends with the line cleared and the cursor shown.
    assert!(
        t.ends_with(&format!("{CLEAR_LINE}{SHOW_CURSOR}")) || t.ends_with(SHOW_CURSOR),
        "{t:?}"
    );
    assert_eq!(t.matches(SHOW_CURSOR).count(), 1);
}

#[test]
fn a_live_spinner_waits_out_its_delay_and_a_drop_clears_it() {
    let w = Shared::default();
    {
        let mut sp = Spinner::live(
            Box::new(w.clone()),
            live_term(true),
            Duration::from_millis(2),
            Duration::from_secs(60),
        );
        sp.set_phase("Spawning lp-demo", "");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(w.text(), "", "a fast operation never shows a spinner");

    let w = Shared::default();
    {
        let mut sp = Spinner::live(
            Box::new(w.clone()),
            live_term(true),
            Duration::from_millis(2),
            Duration::ZERO,
        );
        sp.set_phase("Spawning lp-demo", &"x".repeat(200));
        std::thread::sleep(Duration::from_millis(10));
        // dropped mid-phase (an error path)
    }
    let t = w.text();
    assert!(
        t.contains("\x1b[38;5;105m⠋\x1b[0m \x1b[1;97mSpawning lp-demo\x1b[0m"),
        "{t:?}"
    );
    assert!(t.contains('…'), "a long detail is cut to the width: {t:?}");
    assert!(t.ends_with(&format!("{CLEAR_LINE}{SHOW_CURSOR}")), "{t:?}");
    assert!(!t.contains("✓"), "a dropped phase isn't reported done");
}

#[cfg(unix)]
#[test]
fn signal_guards_install_and_restore() {
    // Installing and dropping leaves the previous dispositions in place.
    let g = SignalGuard::install();
    assert!(g.is_some());
    drop(g);
}

#[test]
fn a_failed_phase_stays_on_screen() {
    let w = Shared::default();
    {
        let mut sp = Spinner::live(
            Box::new(w.clone()),
            live_term(false),
            Duration::from_millis(2),
            Duration::ZERO,
        )
        .layout(Layout { phase: 9, detail: 12 });
        sp.set_phase("snapshot", "pause");
        sp.fail_phase();
        sp.fail_phase(); // nothing running: nothing more
    }
    let t = w.text();
    assert!(t.contains("✗ snapshot   pause         0."), "{t:?}");
    assert_eq!(t.matches('✗').count(), 1, "{t:?}");
    // Plain output printed the phase when it started; failing it adds nothing.
    let mut out = Vec::new();
    {
        let mut sp = Spinner::new(Term::default(), false, &mut out);
        sp.set_phase("boot", "booting");
        sp.fail_phase();
    }
    assert_eq!(String::from_utf8(out).unwrap(), "[boot] booting\n");
}
