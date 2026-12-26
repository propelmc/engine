//! Durable mode's flush (spec §2.3). On Paper and Purpur, the `propel-flush` plugin, linked into
//! the server's `plugins/` before the JVM starts, saves every world and the players on the main
//! thread when the console says `propel:flush <nonce>`, and logs `[PropelFlush] done <nonce>
//! ms=<n>` (or `[PropelFlush] failed <nonce>: <why>`). On Fabric (vanilla), the console's
//! `save-all flush` saves synchronously and logs `Saved the game` ([`saved`]). Init waits for
//! that line, then `syncfs(2)`s the volume. Here is what the lines mean; which one is waited for when, and
//! what else shows that a world is saved, is [`crate::save`]'s.

use std::io;
use std::path::Path;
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

/// Whether `line` tells of an error: by its level, or as part of a stack trace, whatever level that has. A player's
/// line has the level `INFO`.
pub fn is_error(line: &str) -> bool {
    let line = strip_csi(line);
    // `[08:11:03 ERROR]: `, `[12:00:00] [Server thread/ERROR] [minecraft/ChunkMap]: `.
    let (header, said) = line.split_once("]: ").unwrap_or(("", &line));
    let has = |level| header.split(|c: char| !c.is_alphabetic()).any(|w| w == level);
    if has("INFO") {
        return false;
    }
    // `java.io.IOException: No space left on device`, `Caused by: …`, and the frames below them.
    let is_thrown = said.split([' ', ':']).any(|w| {
        let w = w.trim_end();
        (w.ends_with("Exception") || w.ends_with("Error")) && (w.contains('.') || said.starts_with(w))
    });
    let is_frame = said.starts_with(['\t', ' ']) && said.trim_start().starts_with("at ");
    ["ERROR", "FATAL", "SEVERE"].into_iter().any(has) || is_thrown || is_frame
}

/// Whether `line` only draws a frame around others that say something: Paper's watchdog begins with `--- DO NOT
/// REPORT THIS TO PAPER - THIS IS NOT A BUG OR A CRASH`.
pub fn is_banner(line: &str) -> bool {
    message(line).is_some_and(|m| m.starts_with("---"))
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

/// Writes the filesystem holding `dir` back to its disk: `syncfs(2)`, which (unlike `sync(2)`)
/// reports a writeback error — the volume's disk failing, its host out of space — so a flush
/// never claims a save the disk did not take.
pub fn sync_fs(dir: &Path) -> io::Result<()> {
    let f = std::fs::File::open(dir)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `f` is an open descriptor for the call's duration.
        if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "linux"))]
    crate::fsync(&f)?;
    Ok(())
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
    fn sync_fs_syncs_a_dir_and_reports_a_missing_one() {
        let d = tempfile::tempdir().unwrap();
        sync_fs(d.path()).unwrap();
        assert!(sync_fs(&d.path().join("missing")).is_err());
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
    }
}
