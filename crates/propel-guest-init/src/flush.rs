//! Durable mode's flush (spec §2.3). On Paper and Purpur, the `propel-flush` plugin, linked into
//! the server's `plugins/` before the JVM starts, saves every world and the players on the main
//! thread when the console says `propel:flush <nonce>`, and logs `[PropelFlush] done <nonce>
//! ms=<n>` (or `[PropelFlush] failed <nonce>: <why>`). On Fabric (vanilla), the console's
//! `save-all flush` saves synchronously and logs `Saved the game` ([`saved`]). Init waits for
//! that line, then `syncfs(2)`s the volume. Here is what the lines mean; which one is waited for when, and
//! what else shows that a world is saved, is [`crate::save`]'s.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The plugin's log prefix (its `plugin.yml` `prefix`).
pub const TAG: &str = "[PropelFlush]";
/// The console command (`<plugin name>:<command>`).
pub const COMMAND: &str = "propel:flush";

/// Vanilla's flush command and its acknowledgement.
pub const SAVE_ALL: &str = "save-all flush";
pub const SAVED: &str = "Saved the game";
/// The tick barrier after a vanilla save: `save-all flush` blocks the tick it runs in, so the
/// next tick may log `Can't keep up!` — and with the VM paused right after `Saved the game`, it
/// would log it after the wake instead. `list` answers on that next tick, after its overload check.
/// Where a mod has made something else of its answer, the worlds' files have to be at rest instead.
pub const BARRIER: &str = "list";
/// The same on Paper and Purpur, whatever a plugin has made of `list`: there it has to be answered.
pub const OWN_LIST: &str = "minecraft:list";

/// What the plugin said about one nonce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Failed(String),
}

/// The plugin's verdict on `nonce` if `line` carries one. The tag must open the message: the
/// line starts with it, or with one `[…]: ` log header (ANSI colours aside) and then it, so a
/// chat line (`<Bob> [PropelFlush] done …`, even `<Bob> ]: [PropelFlush] …`) never counts. The
/// nonce must be followed by a space, a colon or the end, so `abc` never matches `abcd`'s line.
pub fn outcome(line: &str, nonce: &str) -> Option<Outcome> {
    let at = line.find(TAG)?;
    let head = strip_csi(&line[..at]);
    let header = head.is_empty() || (head.starts_with('[') && head.find("]: ") == Some(head.len() - 3));
    if !header {
        return None;
    }
    let rest = &line[at + TAG.len()..];
    let rest = rest.strip_prefix(' ')?;
    let (verdict, rest) = rest.split_once(' ')?;
    let after = rest.strip_prefix(nonce)?;
    if !(after.is_empty() || after.starts_with(' ') || after.starts_with(':')) {
        return None;
    }
    match verdict {
        "done" => Some(Outcome::Done),
        "failed" => Some(Outcome::Failed(after.trim_start_matches(':').trim().to_owned())),
        _ => None,
    }
}

/// How vanilla 26.x logs a console command's feedback: `[10:23:16] [Server thread/INFO]: System
/// chat: Saved the game` (captured from Fabric 26.3).
const SYSTEM_CHAT: &str = "System chat: ";

/// Whether `line` is the server's own `Saved the game`: the whole message after one `[…]: ` log
/// header (vanilla's `[12:00:00] [Server thread/INFO]: ` included), bare or as vanilla's
/// `System chat: ` feedback, so no player's chat line counts.
pub fn saved(line: &str) -> bool {
    message(line).is_some_and(|m| m == SAVED)
}

/// Whether `line` is `list`'s answer, `There are 0 of a max of 20 players online: ` (captured
/// from Fabric 26.3, after `System chat: `), on the same terms as [`saved`].
pub fn listed(line: &str) -> bool {
    message(line).is_some_and(|m| m.starts_with("There are ") && m.contains(" players online"))
}

/// Whether `line` is how the server says that it doesn't know the console's `command`: it repeats it below `Unknown
/// or incomplete command`, on a line of its own, `propel:flush abc123<--[HERE]` (captured from Paper 26.3), or as a
/// message, `[10:23:16] [Server thread/INFO]: System chat: save-all flush<--[HERE]` (vanilla 26.3).
pub fn is_unknown(line: &str, command: &str) -> bool {
    let said = message(line).unwrap_or_else(|| plain(line));
    said.strip_suffix("<--[HERE]") == Some(command)
}

/// Whether `line` is vanilla's answer to a save that failed, `Unable to save the game (is there enough disk
/// space?)`.
pub fn is_not_saved(line: &str) -> bool {
    message(line).is_some_and(|m| m.starts_with("Unable to save"))
}

/// The levels of a server's log, and whether one tells of trouble.
const LEVELS: [(&str, bool); 8] = [
    ("INFO", false),
    ("DEBUG", false),
    ("TRACE", false),
    ("WARN", true),
    ("WARNING", true),
    ("ERROR", true),
    ("FATAL", true),
    ("SEVERE", true),
];

/// The level of `line`, if it is known, and what it says: `[08:11:03 ERROR]: …`, `[12:00:00] [Server thread/WARN]
/// [minecraft/ChunkMap]: …`, `12:00:00.123 [Server thread] ERROR net.x -- …`. Only what is before anything a player
/// could have written counts.
fn header(line: &str) -> (Option<&'static str>, &str) {
    let level_of = |s: &str| LEVELS.map(|l| l.0).into_iter().find(|l| *l == s);
    let (mut level, mut rest) = (None, line);
    loop {
        if let Some((group, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            level = level.or_else(|| group.split(|c: char| !c.is_alphabetic()).find_map(level_of));
            if let Some(said) = after.strip_prefix(": ") {
                return (level, said);
            }
            rest = after.trim_start();
            continue;
        }
        let (word, after) = rest.split_once(' ').unwrap_or((rest, ""));
        let is_time = word.starts_with(|c: char| c.is_ascii_digit())
            && word.chars().all(|c| c.is_ascii_digit() || "-:.,/TZ+".contains(c));
        if level.is_none() && is_time {
            rest = after.trim_start();
            continue;
        }
        return match level_of(word.trim_end_matches(':')) {
            Some(l) if level.is_none() => (Some(l), after),
            _ => (level, rest),
        };
    }
}

/// Whether a line of `level` that says `said` has the level of trouble, or none that is known. Vanilla passes on
/// with `INFO` what is printed to the standard error, as an exception's trace.
fn troubled<'a>(level: Option<&'static str>, said: &'a str) -> Option<(Option<&'static str>, &'a str)> {
    match level {
        Some(l) if LEVELS.contains(&(l, false)) => said.strip_prefix("[STDERR]: ").map(|said| (None, said)),
        level => Some((level, said)),
    }
}

/// Whether `said` begins as the JVM writes an exception: `java.io.IOException: …`, `Caused by: …`, `Exception in
/// thread "main" …`.
fn is_exception(said: &str) -> bool {
    let said = said.trim_start();
    let of_a_thread = said
        .strip_prefix("Exception in thread \"")
        .and_then(|s| s.split_once("\" "));
    let said = of_a_thread.map_or(said, |(_, said)| said);
    let said = said.strip_prefix("Suppressed: ").unwrap_or(said);
    let said = said.strip_prefix("Caused by: ").unwrap_or(said);
    let name = said.split(':').next().unwrap_or(said).trim_end();
    (name.ends_with("Exception") || name.ends_with("Error"))
        && name.contains('.')
        && name.chars().all(|c| c.is_alphanumeric() || "._$/@-".contains(c))
}

/// Whether `line` tells of an error: by its level, or as part of a stack trace, whatever level that has. A player's
/// line has the level `INFO`, or begins with who it is.
pub fn is_error(line: &str) -> bool {
    let line = strip_csi(line);
    let (level, said) = header(&line);
    let Some((level, said)) = troubled(level, said) else {
        return false;
    };
    let is_warning = level.is_some_and(|l| l.starts_with("WARN"));
    // `Could not save: java.io.IOException: No space left on device`.
    let is_thrown = said.split(' ').any(|w| w.ends_with(':') && is_exception(w));
    let is_frame = said.starts_with(['\t', ' ']) && said.trim_start().starts_with("at ");
    (level.is_some() && (!is_warning || is_thrown)) || is_exception(said) || is_frame
}

/// Whether `line` only draws a frame around others that say something: Paper's watchdog begins with `--- DO NOT
/// REPORT THIS TO PAPER - THIS IS NOT A BUG OR A CRASH`.
pub fn is_banner(line: &str) -> bool {
    message(line).is_some_and(|m| m.starts_with("---"))
}

/// Why a write failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    NoRoom,
    ReadOnly,
    /// Whatever it was, it is no matter of room.
    Other,
}

/// A write that a server says failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedWrite {
    pub why: Why,
    /// The file, where the line names it.
    pub file: Option<PathBuf>,
}

/// How a server's own code says that it couldn't write its world, whatever the reason: Minecraft's classes, as they
/// are in vanilla and in Paper.
const WORLD_NOT_WRITTEN: [&str; 7] = [
    "Failed to write new header to disk",
    "Failed to store chunk",
    "Failed to store entity chunk",
    "Failed to synchronize chunks",
    "Failed to flush chunk storage",
    "Failed to save level",
    "Could not save data",
];

/// The same of Paper's own classes, from 1.19.4 to 26.4. Paper puts the logger's name before what they say, with its
/// package or without: `[ChunkHolderManager] Exception when …`.
const PAPERS_NOT_WRITTEN: [&str; 2] = [
    "Failed to write chunk data for task: ",
    "Exception when flushing regions in world ",
];

/// Reasons in the system's own words, which any server software passes on: `java.io.IOException: No space left on
/// device`; or in SQLite's. Not `File too large`: a plugin says so of an upload, and no file of a world is ever too
/// large for the volume.
const REASONS: [(&str, Why); 9] = [
    ("No space left on device", Why::NoRoom),
    ("Disk quota exceeded", Why::NoRoom),
    ("database or disk is full", Why::NoRoom),
    ("Read-only file system", Why::ReadOnly),
    ("Input/output error", Why::Other),
    ("disk I/O error", Why::Other),
    ("Structure needs cleaning", Why::Other),
    (NO_MORE_FILES, Why::Other),
    ("Cannot allocate memory", Why::Other),
];
const NO_MORE_FILES: &str = "Too many open files";
/// How the JDK says that about a file. It says it of a connection too, and then names nothing.
const OPENS_A_FILE: &[&str] = &["java.nio.file.", "java.io.FileNotFoundException: "];
/// These aren't about a file: a connection, and a program that was to be started (`Cannot run program "git":
/// error=12, …`, since JDK 25 `…, error: 12 (…)`; the exception's cause says it again without the program).
const NOT_OF_A_FILE: &[&str] = &["java.net.", "io.netty.", ": error=", ", error: "];

/// Whether `said` is the server's own word that it couldn't write its world.
fn is_world_not_written(said: &str) -> bool {
    let after_logger = said.strip_prefix('[').and_then(|s| s.split_once("] "));
    let papers = after_logger.map_or(said, |(_, said)| said);
    WORLD_NOT_WRITTEN.iter().any(|w| said.starts_with(w))
        || PAPERS_NOT_WRITTEN.iter().any(|w| papers.starts_with(w))
}

/// The write that failed, if `line` tells of one: by [`is_world_not_written`] or [`REASONS`]. Where nobody knows the
/// line's level, only an exception counts: a player may write anything. And what a plugin says in a message of its own
/// is no reason of the system's, which has the last word: `java.io.IOException: Input/output error`.
pub fn failed_write(line: &str) -> Option<FailedWrite> {
    // Of every line that a server logs: nearly none has them.
    let reason = REASONS.iter().find(|(w, _)| line.contains(w));
    let mut worlds = WORLD_NOT_WRITTEN.iter().chain(&PAPERS_NOT_WRITTEN);
    if reason.is_none() && !worlds.any(|w| line.contains(w)) {
        return None;
    }
    let line = strip_csi(line);
    let (level, said) = header(&line);
    let (level, said) = troubled(level, said)?;
    if level.is_some() && is_world_not_written(said) {
        return Some(FailedWrite {
            why: Why::Other,
            file: None,
        });
    }
    let (words, why) = reason?;
    let is_thrown = said.split(' ').any(|w| w.ends_with(':') && is_exception(w));
    let is_last = said.trim_end().trim_end_matches(')').ends_with(words);
    // What isn't always about a disk must be an exception.
    let counts = match why {
        Why::Other => is_last && (is_exception(said) || (level.is_some() && is_thrown)),
        _ => is_exception(said) || level.is_some(),
    };
    let is_of_a_file = !NOT_OF_A_FILE.iter().any(|w| said.contains(w))
        && (*words != NO_MORE_FILES || OPENS_A_FILE.iter().any(|w| said.contains(w)));
    (counts && is_of_a_file).then(|| FailedWrite {
        why: *why,
        file: file_of(said, words),
    })
}

/// The file that an exception names before its reason `words`: `java.nio.file.FileSystemException: /tmp/a -> /tmp/b:
/// No space left on device` (the last one), `java.io.FileNotFoundException: /tmp/a (Too many open files)`.
fn file_of(said: &str, words: &str) -> Option<PathBuf> {
    let before = said.split(words).next()?;
    let before = before.strip_suffix(": ").or_else(|| before.strip_suffix(" ("))?;
    let file = before.rsplit(": ").next()?;
    let file = file.rsplit(" -> ").next()?;
    file.starts_with('/').then(|| file.into())
}

/// `line` without its colours.
pub fn plain(line: &str) -> String {
    strip_csi(line).trim_end().to_owned()
}

/// A server log line's message: what follows one leading `[…]: ` header, without vanilla's
/// `System chat: ` prefix.
fn message(line: &str) -> Option<String> {
    let line = strip_csi(line);
    if !line.starts_with('[') {
        return None;
    }
    let at = line.find("]: ")?;
    let msg = line[at + 3..].trim_end();
    Some(msg.strip_prefix(SYSTEM_CHAT).unwrap_or(msg).to_owned())
}

/// `s` without its ANSI CSI sequences (`ESC [ … final byte`).
fn strip_csi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A nonce no one on the server can guess: 128 bits from `/dev/urandom` (the clock only where it
/// can't be read), then a counter, so two calls never collide. Lowercase hex, safe on the console.
pub fn nonce() -> String {
    use std::io::Read;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut b = [0u8; 16];
    let random = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
    if random.is_err() {
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        b = ns.to_le_bytes();
    }
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{hex}{:x}", SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Links `jar` as `<server>/<link>` (creating `plugins/`), replacing whatever link or file a
/// previous boot left there.
pub fn link_plugin(server_dir: &Path, link: &str, jar: &Path) -> io::Result<()> {
    let at = server_dir.join(link);
    if let Some(parent) = at.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(&at) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io::Error::new(e.kind(), format!("remove {}: {e}", at.display()))),
    }
    std::os::unix::fs::symlink(jar, &at)
        .map_err(|e| io::Error::new(e.kind(), format!("link {}: {e}", at.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_match_only_their_own_nonce() {
        let l = "[12:00:00 INFO]: [PropelFlush] done abc ms=168";
        assert_eq!(outcome(l, "abc"), Some(Outcome::Done));
        assert_eq!(outcome("[PropelFlush] done abc", "abc"), Some(Outcome::Done));
        assert_eq!(outcome(l, "ab"), None);
        assert_eq!(outcome(l, "abcd"), None);
        assert_eq!(
            outcome("[PropelFlush] failed abc: world nope", "abc"),
            Some(Outcome::Failed("world nope".into()))
        );
        assert_eq!(
            outcome("[PropelFlush] failed abc", "abc"),
            Some(Outcome::Failed(String::new()))
        );
        // A real Paper 26.3 console line (stdin and stdout piped, as in the guest).
        assert_eq!(
            outcome("[02:10:43 INFO]: [PropelFlush] done abc123 ms=4", "abc123"),
            Some(Outcome::Done)
        );
        // ANSI colours around the header are fine.
        assert_eq!(
            outcome(
                "\u{1b}[0m[12:00:00 INFO]: \u{1b}[33m[PropelFlush] done abc",
                "abc"
            ),
            Some(Outcome::Done)
        );
        for no in [
            "[12:00:00 INFO]: <Bob> [PropelFlush] done abc",
            "[12:00:00 INFO]: <Bob> ]: [PropelFlush] done abc",
            "[12:00:00 INFO]: [Not Secure] <Bob> [PropelFlush] done abc",
            "<Bob> [PropelFlush] done abc",
            "[12:00:00 INFO]: [PropelFlush] [PropelFlush] done abc",
            "> propel:flush abc",
            "[PropelFlush] started abc",
            "[PropelFlush]done abc",
            "[PropelFlush] done",
            "[Other] done abc",
        ] {
            assert_eq!(outcome(no, "abc"), None, "{no}");
        }
    }

    #[test]
    fn saved_matches_only_the_servers_own_line() {
        for yes in [
            "[12:00:00] [Server thread/INFO]: Saved the game",
            "[12:00:00 INFO]: Saved the game",
            "\u{1b}[0m[12:00:00] [Server thread/INFO]: Saved the game\u{1b}[0m",
            "[12:00:00] [Server thread/INFO]: Saved the game  ",
            // Fabric 26.3's own line, captured.
            "[10:23:16] [Server thread/INFO]: System chat: Saved the game",
        ] {
            assert!(saved(yes), "{yes}");
        }
        for no in [
            "Saved the game",
            "[12:00:00] [Server thread/INFO]: <Bob> Saved the game",
            "[12:00:00] [Server thread/INFO]: <Bob> ]: Saved the game",
            "[12:00:00] [Server thread/INFO]: [Server] Saved the game",
            "[12:00:00] [Server thread/INFO]: Saving the game (this may take a moment!)",
            "[12:00:00] [Server thread/INFO]: Saved the game!",
            "x [12:00:00 INFO]: Saved the game",
            "[12:00:00] [Server thread/INFO]: System chat: Saving the game (this may take a moment!)",
            "[12:00:00] [Server thread/INFO]: <Bob> System chat: Saved the game",
            "[12:00:00] [Server thread/INFO]: System chat: System chat: Saved the game",
        ] {
            assert!(!saved(no), "{no}");
        }
    }

    #[test]
    fn listed_matches_only_the_servers_list_answer() {
        for yes in [
            // Fabric 26.3's own line, captured.
            "[10:23:30] [Server thread/INFO]: System chat: There are 0 of a max of 20 players online: ",
            "[12:00:00 INFO]: There are 1 of a max of 20 players online: Steve",
        ] {
            assert!(listed(yes), "{yes}");
        }
        for no in [
            "There are 0 of a max of 20 players online: ",
            "[12:00:00] [Server thread/INFO]: <Bob> There are 0 of a max of 20 players online",
            "[12:00:00] [Server thread/INFO]: System chat: There are no players",
        ] {
            assert!(!listed(no), "{no}");
        }
    }

    #[test]
    fn nonces_differ_and_are_console_safe() {
        let (a, b) = (nonce(), nonce());
        assert_ne!(a, b);
        assert!(a.len() > 32, "{a}");
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()), "{a}");
        // Random, not the clock: two nonces share no 128-bit prefix.
        assert_ne!(a[..32], b[..32]);
        assert!(!strip_csi("\u{1b}[1;31mx\u{1b}[0m").contains('\u{1b}'));
        assert_eq!(strip_csi("\u{1b}[1;31mx\u{1b}[0m"), "x");
    }

    #[test]
    fn the_plugin_link_replaces_an_old_one() {
        let d = tempfile::tempdir().unwrap();
        let jar = d.path().join("flush.jar");
        std::fs::write(&jar, b"PK").unwrap();
        link_plugin(d.path(), "plugins/propel-flush.jar", &jar).unwrap();
        let at = d.path().join("plugins/propel-flush.jar");
        assert_eq!(std::fs::read_link(&at).unwrap(), jar);
        std::fs::remove_file(&at).unwrap();
        std::fs::write(&at, b"stale").unwrap();
        link_plugin(d.path(), "plugins/propel-flush.jar", &jar).unwrap();
        assert_eq!(std::fs::read(&at).unwrap(), b"PK");
        // A directory in the way is an error naming the path.
        std::fs::remove_file(&at).unwrap();
        std::fs::create_dir(&at).unwrap();
        let e = link_plugin(d.path(), "plugins/propel-flush.jar", &jar).unwrap_err();
        assert!(e.to_string().contains("propel-flush.jar"), "{e}");
        // So is a server dir that is a file.
        assert!(link_plugin(&jar, "plugins/x.jar", &jar).is_err());
    }

    #[test]
    fn a_refusal_and_an_error_are_told_from_the_rest() {
        let cmd = "propel:flush abc";
        assert!(is_unknown("propel:flush abc<--[HERE]", cmd));
        let vanilla = "[10:23:16] [Server thread/INFO]: System chat: propel:flush abc<--[HERE]";
        assert!(is_unknown(vanilla, cmd));
        assert!(is_unknown("\u{1b}[31mpropel:flush abc<--[HERE]\u{1b}[0m", cmd));
        for no in [
            "propel:flush abcd<--[HERE]",
            "[I]: <Bob> propel:flush abc<--[HERE]",
            "> propel:flush abc",
        ] {
            assert!(!is_unknown(no, cmd), "{no}");
        }
        let failed = "Unable to save the game (is there enough disk space?)";
        assert!(is_not_saved(&format!(
            "[12:00:00] [Server thread/INFO]: System chat: {failed}"
        )));
        assert!(!is_not_saved(&format!(
            "[12:00:00] [Server thread/INFO]: <Bob> {failed}"
        )));
        for yes in [
            "[08:11:03 ERROR]: Failed to save chunk",
            "[12:00:00] [IO-Worker-1/ERROR]: Failed to store chunk",
            "\u{1b}[31m[08:11:03 FATAL]: x",
            "java.io.IOException: No space left on device",
            "[12:00:00] [Server thread/ERROR] [minecraft/ChunkMap]: Failed to store chunk",
            "[08:11:03 WARN]: java.lang.IllegalStateException: x",
            "[08:11:03 WARN]: \tat net.minecraft.Foo.bar(Foo.java:1)",
            "[08:11:03 WARN]: Couldn't save: java.io.IOException: x",
            "Caused by: java.io.IOException",
            "\tat net.minecraft.Foo.bar(Foo.java:1)",
        ] {
            assert!(is_error(yes), "{yes}");
        }
        for no in [
            "[08:11:03 INFO]: <Bob> [x ERROR]: no",
            "[08:11:03 WARN]: Can't keep up!",
            "[08:11:03 INFO]: java.io.IOException: said Bob",
            "[08:11:03 WARN]: An Error may come",
            "at home",
            "java is fun",
        ] {
            assert!(!is_error(no), "{no}");
        }
        assert_eq!(plain("\u{1b}[31mx \n"), "x");
        assert!(is_banner("[08:11:03 ERROR]: ------------------------------"));
        assert!(!is_banner(
            "[08:11:03 ERROR]: The server has not responded for 10 seconds! --- x"
        ));
        // In formats that nobody knows, only what begins like one.
        for yes in [
            "[12:00:00 ERROR] It broke",
            "12:00:00 ERROR: It broke",
            "2026-12-26 12:00:00.123 [Server thread] ERROR net.x.Y -- It broke",
            "[12:00:00] [Server thread/INFO]: [STDERR]: java.lang.Exception: x",
            "Exception in thread \"main\" java.lang.Error: x",
        ] {
            assert!(is_error(yes), "{yes}");
        }
        for no in [
            "[12:00:00] <Bob> ERROR java.io.IOException: x",
            "<Bob> java.io.IOException: x",
            "Bob: ERROR",
            "[12:00:00] [Server thread/INFO]: [STDERR]: all is well",
            "2026-12-26 12:00:00.123 [Server thread] INFO net.x.Y -- <Bob> ERROR",
        ] {
            assert!(!is_error(no), "{no}");
        }
    }

    /// Copied from the consoles of servers that couldn't write: in directories that nothing could be made in, and with
    /// region files that were closed under them.
    #[test]
    fn a_world_that_was_not_written_is_told_by_the_lines_that_servers_log() {
        for real in [
            // Paper 26.3.
            "[19:22:54 ERROR]: [ca.spottedleaf.moonrise.patches.chunk_system.io.MoonriseRegionFileIO] Failed to write chunk data for task: Task for world: 'minecraft:overworld' at (38,37) type: CHUNK_DATA, hash: 15775508",
            "[19:22:54 ERROR]: Failed to save level ./world",
            "[19:39:33 ERROR]: Could not save data to scoreboard.dat",
            // Paper 1.21.11.
            "[19:27:33 ERROR]: [ca.spottedleaf.moonrise.patches.chunk_system.io.MoonriseRegionFileIO] Failed to write chunk data for task: Task for world: 'world' at (36,43) type: CHUNK_DATA, hash: 1514223839",
            "[19:27:38 ERROR]: [ChunkHolderManager] Exception when flushing regions in world 'world'",
            "[19:27:33 ERROR]: Failed to save level ./world",
            // Vanilla 26.3.
            "[19:32:06] [IO-Worker-5/ERROR]: Failed to store chunk [37, 40]",
            "[19:32:06] [IO-Worker-5/ERROR]: Failed to store entity chunk [37, 40]",
            "[19:32:59] [Server thread/ERROR]: Failed to save level ./world",
        ] {
            let it = failed_write(real).unwrap_or_else(|| panic!("{real}"));
            assert_eq!((it.why, it.file), (Why::Other, None), "{real}");
        }
    }

    #[test]
    fn a_write_that_failed_is_told_by_the_servers_words_or_the_systems() {
        let of = |line| failed_write(line).map(|f| (f.why, f.file.map(|p| p.display().to_string())));
        for (yes, why) in [
            ("java.io.IOException: No space left on device", Why::NoRoom),
            (
                "[08:11:03 ERROR]: Failed to save: java.nio.file.FileSystemException: ./world/level.dat: Read-only file system",
                Why::ReadOnly,
            ),
            ("[08:11:03 WARN]: [Shop] No space left on device", Why::NoRoom),
            ("Caused by: java.io.IOException: Input/output error", Why::Other),
            (
                "\tSuppressed: java.io.IOException: Structure needs cleaning",
                Why::Other,
            ),
            ("java.io.IOException: Cannot allocate memory", Why::Other),
            (
                "[12:00:00] [Server thread/INFO]: [STDERR]: java.io.IOException: No space left on device",
                Why::NoRoom,
            ),
            (
                "org.sqlite.SQLiteException: [SQLITE_FULL] Insertion failed because database is full (database or disk is full)",
                Why::NoRoom,
            ),
            (
                "org.sqlite.SQLiteException: [SQLITE_IOERR] Some kind of disk I/O error occurred (disk I/O error)",
                Why::Other,
            ),
            // In a mod loader's format.
            (
                "[12:00:00] [IO-Worker-3/ERROR] [minecraft/IOWorker]: Failed to store chunk [3, 4]",
                Why::Other,
            ),
            (
                "[12:00:00 ERROR] Could not save data to ./world/data/x.dat",
                Why::Other,
            ),
        ] {
            assert_eq!(of(yes), Some((why, None)), "{yes}");
        }
        let files = "java.nio.file.FileSystemException: /srv/server/a: b -> /tmp/c: Too many open files";
        assert_eq!(of(files), Some((Why::Other, Some("/tmp/c".into()))));
        let file = "java.io.FileNotFoundException: /srv/server/x (Too many open files)";
        assert_eq!(of(file), Some((Why::Other, Some("/srv/server/x".into()))));
        for no in [
            "[08:11:03 INFO]: <Bob> No space left on device",
            "[12:00:00] [Server thread/INFO] [minecraft/MinecraftServer]: <Bob> No space left on device",
            "\u{1b}[33m[12:00:00] [Async Chat Thread - #0/INFO]: <Bob> x ERROR]: No space left on device",
            "[08:11:03 INFO]: Failed to store chunk",
            "[08:11:03 ERROR]: [Shop] Failed to save chunk",
            "[08:11:03 ERROR]: [Shop] Failed to store chunk",
            "[08:11:03 ERROR]: [Shop] Failed to write chunk data",
            "[08:11:03 INFO]: [x] Failed to write chunk data for task: said Bob",
            // A plugin's own words, or about what is no file.
            "java.io.IOException: File too large: 12 MB, at most 8",
            "java.io.IOException: File too large",
            "java.io.IOException: Input/output error: the shop's server is away",
            "Caused by: java.io.IOException: error=12, Cannot allocate memory",
            "java.io.IOException: Cannot run program \"git\": Exec failed, error: 12 (Cannot allocate memory)",
            "Caused by: java.io.IOException: Exec failed, error: 24 (Too many open files)",
            "io.netty.channel.unix.Errors$NativeIoException: accept(..) failed: Too many open files",
            "io.netty.channel.unix.Errors$NativeIoException: recvAddress(..) failed: Cannot allocate memory",
            "java.io.IOException: Too many open files",
            // Nobody knows the format: whatever a player says.
            "[12:00:00] <Bob> java.io.IOException: Input/output error",
            "<Bob> No space left on device",
            "Bob: java.io.IOException: No space left on device",
            "Failed to write chunk data for task: x",
            "Failed to store chunk [3, 4]",
            // Not about a file.
            "java.net.SocketException: Too many open files",
            "java.net.SocketException: Cannot allocate memory",
            "java.io.IOException: Cannot run program \"git\": error=12, Cannot allocate memory",
            "java.nio.channels.ClosedChannelException",
        ] {
            assert_eq!(of(no), None, "{no}");
        }
    }
}
