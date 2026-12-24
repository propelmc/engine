//! `load_plugins`: takes a request's files off the control connection and has the load agent in the
//! JVM (`guest/load`) make the server's of them ([`propel_proto::plugins`] has the exchange).
//!
//! The files wait in [`STAGING`] in the server's directory, so on its filesystem: what the agent refuses
//! was never in place, and what it takes only gets another name. The agent is asked like the renew
//! agent, by a connection to its Unix socket, with the directory's path as the one line. Its answer is
//! [`parse`]d.

use propel_proto::control::ControlErrorCode as Code;
use propel_proto::line::{Line, read_line};
use propel_proto::plugins::{self, LoadedPlugin, PluginFile};
use sha2::{Digest, Sha256};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where a request's files wait, relative to the server's directory.
pub const STAGING: &str = ".propel/late-plugins";
/// The longest answer read: a line per plugin, or an exception's message.
const MAX_LINE: usize = 16 << 10;
/// What the server keeps free for its own files when a request's are in place.
const SPARE: u64 = 16 << 20;

type Fail = (Code, String);

fn refused(why: impl Into<String>) -> Fail {
    (Code::PluginsRefused, why.into())
}

/// Why `files` can't be taken into the server directory `server`, before any of them is sent.
pub fn check(server: &Path, files: &[PluginFile]) -> Result<(), Fail> {
    if let Some(p) = plugins::request_problem(files) {
        return Err(refused(p));
    }
    let need = files.iter().map(|f| f.bytes).sum::<u64>() + SPARE;
    match free_bytes(server) {
        Ok(free) if free < need => Err(refused(format!(
            "{} MiB are free for the server's files, and these plugins need {} (vm.run_mib in the recipe)",
            free >> 20,
            need.div_ceil(1 << 20)
        ))),
        Ok(_) => Ok(()),
        Err(e) => Err((Code::Internal, format!("statvfs {}: {e}", server.display()))),
    }
}

/// What root may still write to the filesystem of `dir`.
fn free_bytes(dir: &Path) -> io::Result<u64> {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
    // SAFETY: a zeroed statvfs is a valid out-buffer, and `path` a C string.
    let s = unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        crate::cvt(libc::statvfs(path.as_ptr(), &mut s))?;
        s
    };
    #[allow(clippy::unnecessary_cast, reason = "u32 or u64, by the platform")]
    Ok(s.f_bfree as u64 * s.f_frsize as u64)
}

/// A request's files on their way: gone with this value, but for what the agent has moved.
#[derive(Debug)]
pub struct Staging {
    dir: PathBuf,
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Staging {
    /// An empty one in the server directory `server`, in place of what a guest that was killed left.
    pub fn new(server: &Path) -> Result<Staging, Fail> {
        let dir = server.join(STAGING);
        let io = |e: io::Error| (Code::Internal, format!("create {}: {e}", dir.display()));
        match std::fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io(e)),
            _ => {}
        }
        std::fs::create_dir_all(&dir).map_err(io)?;
        Ok(Staging { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Reads all of `files` off `r`. What can't be kept is read all the same, so that the host, which
    /// is still sending, gets to the answer. `Err` of the outer result: the host has gone.
    pub fn receive(&self, r: &mut impl Read, files: &[PluginFile]) -> io::Result<Result<(), Fail>> {
        let mut result = Ok(());
        for f in files {
            let mut body = r.take(f.bytes);
            if result.is_ok() {
                result = self.keep(&mut body, f)?;
            }
            io::copy(&mut body, &mut io::sink())?;
            if body.limit() > 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(result)
    }

    fn keep(&self, body: &mut impl Read, f: &PluginFile) -> io::Result<Result<(), Fail>> {
        let path = self.dir.join(&f.dest);
        let failed = |e: io::Error| Ok(Err(refused(format!("{} can't be written: {e}", f.dest))));
        let created = std::fs::create_dir_all(path.parent().expect("in plugins/"))
            .and_then(|()| std::fs::File::create(&path));
        let mut out = match created {
            Ok(o) => o,
            Err(e) => return failed(e),
        };
        let mut hash = Sha256::new();
        let mut buf = vec![0; 64 << 10];
        loop {
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            hash.update(&buf[..n]);
            if let Err(e) = out.write_all(&buf[..n]) {
                return failed(e);
            }
        }
        let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        Ok(if got == f.sha256 {
            Ok(())
        } else {
            Err(refused(format!("{} has sha256 {got}, not {}", f.dest, f.sha256)))
        })
    }
}

/// Has the agent at `socket` load what is in `staging`, answered by `deadline`.
pub fn load(socket: &Path, staging: &Path, deadline: Instant) -> Result<Vec<LoadedPlugin>, Fail> {
    let gone = |e: io::Error| (Code::Internal, format!("the load agent: {e}"));
    let mut s = UnixStream::connect(socket).map_err(|e| {
        let why = format!("no load agent in the server ({}: {e})", socket.display());
        (Code::Internal, why)
    })?;
    s.write_all(format!("{}\n", staging.display()).as_bytes())
        .map_err(gone)?;
    let mut lines = Vec::new();
    let mut r = BufReader::new(s);
    loop {
        // Of at least a moment: a timeout of 0 would be none.
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        // Best effort: macOS refuses one where the peer has gone, which the read then tells.
        let _ = r.get_ref().set_read_timeout(Some(left));
        let mut line = Vec::new();
        match read_line(&mut r, MAX_LINE, &mut line) {
            Ok(Line::Complete) => lines.push(String::from_utf8_lossy(&line).trim_end().to_owned()),
            Ok(Line::Eof) => return parse(&lines),
            Ok(Line::TooLong) => {
                return Err((
                    Code::Internal,
                    format!("the load agent answered over {MAX_LINE} bytes"),
                ));
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err((Code::Timeout, "the server isn't done with the plugins".into()));
            }
            Err(e) => return Err(gone(e)),
        }
    }
}

/// The agent's answer: `loaded<TAB>name<TAB>version` for each plugin and then `ok`, or alone
/// `refused<TAB>why` (nothing was in place yet) or `failed<TAB>why`.
fn parse(lines: &[String]) -> Result<Vec<LoadedPlugin>, Fail> {
    let strange = || (Code::Internal, format!("the load agent answered {lines:?}"));
    let (last, plugins) = lines.split_last().ok_or_else(|| {
        // The JVM ended, or its answer would be there.
        (
            Code::JavaNotRunning,
            "the server ended as it loaded the plugins".to_owned(),
        )
    })?;
    if let Some(why) = last.strip_prefix("refused\t") {
        return Err(refused(why));
    }
    if let Some(why) = last.strip_prefix("failed\t") {
        return Err((Code::PluginsFailed, why.to_owned()));
    }
    let loaded = |l: &String| {
        let (name, version) = l.strip_prefix("loaded\t")?.split_once('\t')?;
        Some(LoadedPlugin {
            name: name.into(),
            version: version.into(),
        })
    };
    match plugins.iter().map(loaded).collect::<Option<Vec<_>>>() {
        Some(p) if last == "ok" && !p.is_empty() => Ok(p),
        _ => Err(strange()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::load_agent;

    fn file(dest: &str, body: &[u8]) -> PluginFile {
        PluginFile {
            dest: dest.into(),
            bytes: body.len() as u64,
            sha256: Sha256::digest(body).iter().map(|b| format!("{b:02x}")).collect(),
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[test]
    fn a_request_is_checked_before_it_is_sent() {
        let d = tempfile::tempdir().unwrap();
        let jar = file("plugins/A.jar", b"a");
        assert_eq!(check(d.path(), std::slice::from_ref(&jar)), Ok(()));
        let (code, why) = check(d.path(), &[jar.clone(), file("ops.json", b"")]).unwrap_err();
        assert_eq!(code, Code::PluginsRefused);
        assert!(why.contains("isn't in plugins/"), "{why}");
        let (code, why) = check(&d.path().join("gone"), &[jar]).unwrap_err();
        assert_eq!(code, Code::Internal);
        assert!(why.starts_with("statvfs "), "{why}");
        assert!(free_bytes(Path::new("a\0b")).is_err());
    }

    #[test]
    fn files_wait_in_a_directory_of_their_own() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(STAGING);
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::write(dir.join("plugins/old.jar"), "left by another").unwrap();
        let (a, b) = (vec![7u8; 200_000], b"x: 1\n".to_vec());
        let files = [
            file("plugins/A.jar", &a),
            file("plugins/A/deep/c.yml", &b),
            file("plugins/e", b""),
        ];
        let mut sent = [a.clone(), b.clone(), b"{\"id\":2}".to_vec()].concat();
        {
            let s = Staging::new(d.path()).unwrap();
            assert_eq!(s.dir(), dir);
            let mut r = &sent[..];
            assert_eq!(s.receive(&mut r, &files).unwrap(), Ok(()));
            assert_eq!(r, b"{\"id\":2}", "nothing of the next request is read");
            assert_eq!(std::fs::read(dir.join("plugins/A.jar")).unwrap(), a);
            assert_eq!(std::fs::read(dir.join("plugins/A/deep/c.yml")).unwrap(), b);
            assert_eq!(std::fs::read(dir.join("plugins/e")).unwrap(), b"");
            assert!(!dir.join("plugins/old.jar").exists());
        }
        assert!(!dir.exists(), "gone with the request");

        // One changed byte: refused, and all of it is read.
        sent[3] = 8;
        let s = Staging::new(d.path()).unwrap();
        let mut r = &sent[..];
        let (code, why) = s.receive(&mut r, &files).unwrap().unwrap_err();
        assert_eq!(code, Code::PluginsRefused);
        assert!(why.starts_with("plugins/A.jar has sha256 "), "{why}");
        assert_eq!(r, b"{\"id\":2}");
        // The host went away halfway.
        for cut in [10, a.len() + 1] {
            let e = s.receive(&mut &sent[..cut], &files).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        }
        // A file where a directory has to be.
        let clash = [
            file("plugins/x", b"1"),
            file("plugins/x/y", b"2"),
            file("plugins/z", b"3"),
        ];
        let mut r = &b"123"[..];
        let (_, why) = s.receive(&mut r, &clash).unwrap().unwrap_err();
        assert!(why.starts_with("plugins/x/y can't be written: "), "{why}");
        assert!(r.is_empty());
        drop(s);
        // Nor is there a place for the directory itself.
        std::fs::write(d.path().join("file"), "").unwrap();
        let (code, why) = Staging::new(&d.path().join("file")).unwrap_err();
        assert_eq!(code, Code::Internal);
        assert!(why.starts_with("create "), "{why}");
    }

    #[test]
    fn reads_the_agents_answers() {
        let lines = |t: &str| t.lines().map(str::to_owned).collect::<Vec<_>>();
        // As the agent writes them (`guest/load/check` matches the same lines).
        let p = parse(&lines(
            "loaded\tLuckPerms\t5.5.71\nloaded\tMy_Plugin\t1.0 \"b\"\nok\n",
        ))
        .unwrap();
        assert_eq!(p[0].name, "LuckPerms");
        assert_eq!(
            (p[1].name.as_str(), p[1].version.as_str()),
            ("My_Plugin", "1.0 \"b\"")
        );
        assert_eq!(
            parse(&lines("refused\tA.jar needs B")).unwrap_err(),
            (Code::PluginsRefused, "A.jar needs B".into())
        );
        assert_eq!(
            parse(&lines("failed\tA did not enable")).unwrap_err(),
            (Code::PluginsFailed, "A did not enable".into())
        );
        assert_eq!(parse(&[]).unwrap_err().0, Code::JavaNotRunning);
        for bad in [
            "ok",
            "loaded\tA\t1",
            "loaded\tA\nok",
            "what\nok",
            "loaded\tA\t1\nfine",
        ] {
            let (code, why) = parse(&lines(bad)).unwrap_err();
            assert_eq!(code, Code::Internal, "{bad}");
            assert!(why.starts_with("the load agent answered "), "{why}");
        }
    }

    #[test]
    fn asks_the_agent_with_the_directory() {
        let d = tempfile::tempdir().unwrap();
        let socket = d.path().join("load.sock");
        let staging = Path::new("/srv/server/.propel/late-plugins");
        let (code, why) = load(&socket, staging, soon()).unwrap_err();
        assert_eq!(code, Code::Internal);
        assert!(why.starts_with("no load agent in the server"), "{why}");

        let asked = load_agent(&socket, |dir| {
            assert_eq!(dir, Path::new("/srv/server/.propel/late-plugins"));
            "loaded\tA\t1\nok\n".into()
        });
        let p = load(&socket, staging, soon()).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);

        let at = |name: &str, answer: String| {
            let socket = d.path().join(name);
            load_agent(&socket, move |_| answer.clone());
            load(&socket, staging, soon()).unwrap_err()
        };
        assert_eq!(at("silent", String::new()).0, Code::JavaNotRunning);
        assert!(
            at("long", "x".repeat(MAX_LINE + 1))
                .1
                .contains("over 16384 bytes")
        );

        // Never accepted, so never answered.
        let wedged = d.path().join("wedged");
        let _l = std::os::unix::net::UnixListener::bind(&wedged).unwrap();
        let t = Instant::now() + Duration::from_millis(50);
        assert_eq!(load(&wedged, staging, t).unwrap_err().0, Code::Timeout);
    }
}
