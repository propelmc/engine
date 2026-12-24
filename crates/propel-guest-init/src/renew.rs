//! Asks the agent in the JVM (`guest/renew`), over its Unix socket, for new random numbers or for the chunks
//! around a player to stay loaded: one line the request, one line the answer.

use propel_proto::control::{HoldChunksResult, RenewRandomResult};
use propel_proto::line::{Line, read_line};
use std::io::{self, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// The longest answer read: an `err` line carries an exception's message.
const MAX_ANSWER: usize = 4 << 10;

/// One renewal, answered within `timeout`.
pub fn renew(socket: &Path, timeout: Duration) -> Result<RenewRandomResult, String> {
    let answer = ask(socket, "renew", timeout)?;
    renewed(&answer).ok_or_else(|| format!("the renew agent answered {answer:?}"))
}

/// The chunks up to `radius` away from `player` (a name without a space) and the spawn stay loaded when it
/// leaves.
pub fn hold(socket: &Path, player: &str, radius: u32, timeout: Duration) -> Result<HoldChunksResult, String> {
    let answer = ask(socket, &format!("hold {player} {radius}"), timeout)?;
    held(&answer).ok_or_else(|| format!("the renew agent answered {answer:?}"))
}

/// What follows the `ok ` of its answer to `request`; an error is `err <why>`.
fn ask(socket: &Path, request: &str, timeout: Duration) -> Result<String, String> {
    let mut s = UnixStream::connect(socket).map_err(|e| format!("connect {}: {e}", socket.display()))?;
    s.set_read_timeout(Some(timeout))
        .and_then(|()| s.set_write_timeout(Some(timeout)))
        .map_err(|e| format!("set the timeouts: {e}"))?;
    s.write_all(format!("{request}\n").as_bytes())
        .map_err(|e| format!("ask the renew agent: {e}"))?;
    let mut line = Vec::new();
    match read_line(&mut BufReader::new(s), MAX_ANSWER, &mut line) {
        Ok(Line::Complete) => {
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end();
            match (line.strip_prefix("ok "), line.strip_prefix("err ")) {
                (Some(answer), _) => Ok(answer.to_owned()),
                (_, Some(why)) => Err(format!("the renew agent failed: {why}")),
                _ => Err(format!("the renew agent answered {line:?}")),
            }
        }
        Ok(Line::Eof) => Err("the renew agent closed the connection without an answer".into()),
        Ok(Line::TooLong) => Err(format!("the renew agent's answer exceeds {MAX_ANSWER} bytes")),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Err(format!(
            "no answer from the renew agent within {} ms",
            timeout.as_millis()
        )),
        Err(e) => Err(format!("read the renew agent's answer: {e}")),
    }
}

/// `chunks=<n> loaded=<n>`.
fn held(answer: &str) -> Option<HoldChunksResult> {
    let (chunks, loaded) = answer.strip_prefix("chunks=")?.split_once(" loaded=")?;
    Some(HoldChunksResult {
        chunks: chunks.parse().ok()?,
        loaded: loaded.parse().ok()?,
    })
}

/// `generators=<n> threads=<n> server=<rest of the line>`.
fn renewed(answer: &str) -> Option<RenewRandomResult> {
    let rest = answer.strip_prefix("generators=")?;
    let (generators, rest) = rest.split_once(" threads=")?;
    let (threads, server) = rest.split_once(" server=")?;
    Some(RenewRandomResult {
        generators: generators.parse().ok()?,
        threads: threads.parse().ok()?,
        server: server.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::renew_agent;

    const TIMEOUT: Duration = Duration::from_secs(10);

    /// The answers are what the agent prints (`guest/renew/check` matches the same lines).
    #[test]
    fn asks_in_one_line_and_reads_the_answer() {
        let d = tempfile::tempdir().unwrap();
        let socket = d.path().join("agent");
        let asked = renew_agent(&socket, |request| match request {
            "renew" => "ok generators=118 threads=46 server=failed: java.lang.Exception: a b=c\n".into(),
            "hold PropelWarmup 5" => "ok chunks=132 loaded=121\n".into(),
            _ => format!("err no such request: {request}\n"),
        });
        assert_eq!(
            renew(&socket, TIMEOUT),
            Ok(RenewRandomResult {
                generators: 118,
                threads: 46,
                server: "failed: java.lang.Exception: a b=c".into()
            })
        );
        assert_eq!(
            hold(&socket, "PropelWarmup", 5, TIMEOUT),
            Ok(HoldChunksResult {
                chunks: 132,
                loaded: 121
            })
        );
        assert_eq!(
            hold(&socket, "Alice", 5, TIMEOUT).unwrap_err(),
            "the renew agent failed: no such request: hold Alice 5"
        );
        assert_eq!(asked.lock().unwrap().len(), 3);
    }

    #[test]
    fn names_what_went_wrong() {
        let d = tempfile::tempdir().unwrap();
        let e = renew(&d.path().join("nobody"), TIMEOUT).unwrap_err();
        assert!(e.starts_with("connect "), "{e}");
        let at = |name: &str, answer: &str| {
            let (socket, answer) = (d.path().join(name), answer.to_owned());
            renew_agent(&socket, move |_| answer.clone());
            socket
        };
        let e = renew(&at("silent", ""), TIMEOUT).unwrap_err();
        assert!(e.contains("without an answer"), "{e}");
        let e = renew(&at("long", &"x".repeat(MAX_ANSWER + 1)), TIMEOUT).unwrap_err();
        assert!(e.contains("exceeds"), "{e}");
        for (i, bad) in [
            "ok",
            "what",
            "ok generators=x threads=1 server=none",
            "ok generators=1 threads=-1 server=none",
            "ok generators=1 threads=1",
            "ok chunks=1",
            "ok chunks=1 loaded=",
        ]
        .into_iter()
        .enumerate()
        {
            let socket = at(&format!("bad-{i}"), &format!("{bad}\n"));
            for e in [
                renew(&socket, TIMEOUT).unwrap_err(),
                hold(&socket, "Alice", 5, TIMEOUT).unwrap_err(),
            ] {
                assert!(e.contains("the renew agent answered"), "{bad}: {e}");
            }
        }
    }

    #[test]
    fn gives_a_wedged_jvm_up_at_the_deadline() {
        let d = tempfile::tempdir().unwrap();
        let socket = d.path().join("wedged");
        // Connected by the kernel's backlog, never accepted.
        let _l = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let e = renew(&socket, Duration::from_millis(50)).unwrap_err();
        assert!(e.contains("within 50 ms"), "{e}");
    }
}
