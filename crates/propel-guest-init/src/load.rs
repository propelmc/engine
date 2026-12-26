//! `load_plugins`: takes a request's files off the control connection and has the load agent in the
//! JVM (`guest/load`) make the server's of them ([`propel_proto::plugins`] has the exchange).
//!
//! The files wait in [`STAGING`] in the server's directory, so on its filesystem: what the agent refuses
//! was never in place, and what it takes only gets another name. The agent is asked like the renew
//! agent, by a connection to its Unix socket, with the directory's path as the one line. Its answer is
//! [`parse`]d.
//!
//! A [`Fail`] here is an error reply: the server is as it was, and the plugins have nothing to do with
//! it. Everything else is a [`LoadPluginsResult`].

use propel_proto::control::ControlErrorCode as Code;
use propel_proto::plugins::{
    self, LoadPluginsResult, Loaded, LoadedPlugin, NotLoaded, PluginFile, Shared, Unlike,
};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where a request's files wait, relative to the server's directory.
pub const STAGING: &str = ".propel/late-plugins";
/// The longest answer read. The agent's are far shorter.
const MAX_ANSWER: usize = 256 << 10;
/// What the server keeps free for its own files when a request's are in place.
const SPARE: u64 = 16 << 20;
/// How long a JVM that has broken off its answer may take to exit.
pub(crate) const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Why nothing came of a request, the server being as it was.
type Fail = (Code, String);

/// Why `files` can't be taken into the server directory `server`, before any of them is sent. None are a
/// question after the plugins that run.
pub fn check(server: &Path, files: &[PluginFile]) -> Result<(), Fail> {
    if files.is_empty() {
        return Ok(());
    }
    // The host has checked them too, and says what is wrong with them.
    if let Some(p) = plugins::request_problem(files) {
        return Err((Code::BadRequest, p));
    }
    let need = room(files);
    match free_bytes(server) {
        Ok(free) if free < need => Err((
            Code::NoRoom,
            format!(
                "{} MiB are free for the server's files, and these plugins need {} (vm.run_mib in the recipe)",
                free >> 20,
                need.div_ceil(1 << 20)
            ),
        )),
        Ok(_) => Ok(()),
        Err(e) => Err((Code::Internal, format!("statvfs {}: {e}", server.display()))),
    }
}

/// What `files` take. A jar counts twice: Paper up to 1.21.11 writes a copy of each for its own names.
fn room(files: &[PluginFile]) -> u64 {
    let each = |f: &PluginFile| {
        if plugins::is_jar(&f.dest) {
            2 * f.bytes
        } else {
            f.bytes
        }
    };
    files.iter().map(each).sum::<u64>() + SPARE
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
        let failed = |e: io::Error| Ok(Err((Code::Internal, format!("{} can't be written: {e}", f.dest))));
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
            Err((
                Code::Internal,
                format!("{} has sha256 {got}, not {}", f.dest, f.sha256),
            ))
        })
    }
}

/// Has the agent at `socket` load what is in `staging`, answered within `timeout`. `exit` waits as long
/// as it is told for the JVM to end, and says with what code it did.
pub fn load(
    socket: &Path,
    staging: &Path,
    timeout: Duration,
    exit: impl Fn(Duration) -> Option<i32>,
) -> Result<LoadPluginsResult, Fail> {
    let began = Instant::now();
    let mut s = UnixStream::connect(socket).map_err(|e| match exit(Duration::ZERO) {
        Some(code) => (Code::JavaNotRunning, format!("the JVM exited with {code}")),
        None => {
            let why = format!(
                "this server has no agent that loads plugins ({}: {e})",
                socket.display()
            );
            (Code::Unsupported, why)
        }
    })?;
    // From here on the agent may have begun.
    let answer = s
        .write_all(format!("{}\n", staging.display()).as_bytes())
        .and_then(|()| read_answer(&mut s, began + timeout));
    let not_loaded = |theirs, why: String| {
        Ok(LoadPluginsResult::NotLoaded(NotLoaded {
            why,
            plugin: None,
            changed: true,
            theirs,
        }))
    };
    match answer {
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => not_loaded(
            false,
            format!("the server wasn't done with them after {timeout:?}"),
        ),
        Ok(text) if text.ends_with('\n') => parse(&text, began),
        // It broke off, or never got to a word.
        _ => match exit(EXIT_GRACE) {
            Some(code) => not_loaded(true, format!("the server exited with {code} as it loaded them")),
            None => not_loaded(false, "the load agent broke off its answer".into()),
        },
    }
}

/// All that the agent says until it closes `s`.
fn read_answer(s: &mut UnixStream, deadline: Instant) -> io::Result<String> {
    let mut said = Vec::new();
    let mut buf = [0; 4096];
    loop {
        // Of at least a moment: a timeout of 0 would be none.
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        // Best effort: macOS refuses one where the peer has gone, which the read then tells.
        let _ = s.set_read_timeout(Some(left));
        match s.read(&mut buf) {
            Ok(0) => return Ok(String::from_utf8_lossy(&said).into_owned()),
            Ok(n) if said.len() + n > MAX_ANSWER => {
                return Err(io::Error::other(format!("over {MAX_ANSWER} bytes")));
            }
            Ok(n) => said.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The agent's answer, as `guest/load`'s `Answer` writes it: lines that begin with a word and a tab. When
/// the plugins run: `loaded`, name and version of each, `shared` ([`shared`]), `unlike`, whose it is, what,
/// and who else has a part in it, `off` and a plugin from before, `busy` and one that is at work, `problem`
/// and what it is, and at last `ok`.
/// Else one line, which may end with a tab and the plugin's name:
///
/// | word | the server | the plugins' doing |
/// |---|---|---|
/// | `unable` | as it was | no |
/// | `refused` | as it was | yes |
/// | `failed` | changed | yes |
/// | `broken` | changed | no |
fn parse(text: &str, began: Instant) -> Result<LoadPluginsResult, Fail> {
    let not_loaded = |changed, theirs, said: &str| {
        let (why, plugin) = said.split_once('\t').map_or((said, None), |(w, p)| (w, Some(p)));
        Ok(LoadPluginsResult::NotLoaded(NotLoaded {
            why: why.into(),
            plugin: plugin.map(str::to_owned),
            changed,
            theirs,
        }))
    };
    let mut all = Loaded {
        plugins: Vec::new(),
        problems: Vec::new(),
        shared: Vec::new(),
        unlike: Vec::new(),
        off: Vec::new(),
        busy: Vec::new(),
        load_ms: began.elapsed().as_millis() as u64,
    };
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        match line.split_once('\t') {
            Some(("unable", why)) => return Err((Code::Unsupported, why.into())),
            Some(("refused", why)) => return not_loaded(false, true, why),
            Some(("failed", why)) => return not_loaded(true, true, why),
            Some(("broken", why)) => return not_loaded(true, false, why),
            Some(("problem", what)) => all.problems.push(what.into()),
            Some(("shared", said)) if let Some(s) = shared(said) => all.shared.push(s),
            Some(("unlike", said))
                if let [plugin, what, beside @ ..] = &said.split('\t').collect::<Vec<_>>()[..] =>
            {
                all.unlike.push(Unlike {
                    plugin: (*plugin).into(),
                    what: (*what).into(),
                    beside: beside.iter().map(|&p| p.into()).collect(),
                });
            }
            Some(("off", plugin)) => all.off.push(plugin.into()),
            Some(("busy", plugin)) => all.busy.push(plugin.into()),
            Some(("loaded", plugin)) if let Some((name, version)) = plugin.split_once('\t') => {
                all.plugins.push(LoadedPlugin {
                    name: name.into(),
                    version: version.into(),
                });
            }
            None if line == "ok" && lines.next().is_none() => return Ok(LoadPluginsResult::Loaded(all)),
            _ => break,
        }
    }
    not_loaded(true, false, &format!("the load agent answered {text:?}"))
}

/// A command, whose it is, and then how each plugin came to it, a space, and that plugin's name.
fn shared(said: &str) -> Option<Shared> {
    let mut fields = said.split('\t');
    let (command, has) = (fields.next()?.to_owned(), fields.next()?.to_owned());
    let of = fields.map(|f| {
        f.split_once(' ')
            .map(|(how, plugin)| (plugin.to_owned(), how.to_owned()))
    });
    let of = of.collect::<Option<_>>()?;
    Some(Shared { command, has, of })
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

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn runs_on(_: Duration) -> Option<i32> {
        None
    }

    fn not_loaded(why: &str, changed: bool, theirs: bool) -> LoadPluginsResult {
        about(None, why, changed, theirs)
    }

    fn about(plugin: Option<&str>, why: &str, changed: bool, theirs: bool) -> LoadPluginsResult {
        LoadPluginsResult::NotLoaded(NotLoaded {
            why: why.into(),
            plugin: plugin.map(str::to_owned),
            changed,
            theirs,
        })
    }

    #[test]
    fn a_request_is_checked_before_it_is_sent() {
        let d = tempfile::tempdir().unwrap();
        let jar = file("plugins/A.jar", b"a");
        assert_eq!(check(d.path(), std::slice::from_ref(&jar)), Ok(()));
        // Which plugins run can be asked of a server that has no room for any.
        assert_eq!(check(&d.path().join("gone"), &[]), Ok(()));
        let (code, why) = check(d.path(), &[jar.clone(), file("ops.json", b"")]).unwrap_err();
        assert_eq!(code, Code::BadRequest);
        assert!(why.contains("isn't in plugins/"), "{why}");
        // Room for a jar and the copy of it that a server may make.
        assert_eq!(
            room(&[jar.clone(), file("plugins/A/x.yml", b"xyz")]),
            2 + 3 + SPARE
        );
        let huge = PluginFile {
            bytes: plugins::MAX_BYTES,
            ..jar.clone()
        };
        let free = free_bytes(d.path()).unwrap();
        match check(d.path(), &[huge]) {
            Ok(()) => assert!(free >= 2 * plugins::MAX_BYTES + SPARE),
            Err((code, why)) => assert_eq!((code, why.contains("vm.run_mib")), (Code::NoRoom, true)),
        }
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

        // One changed byte: not taken, and all of it is read.
        sent[3] = 8;
        let s = Staging::new(d.path()).unwrap();
        let mut r = &sent[..];
        let (code, why) = s.receive(&mut r, &files).unwrap().unwrap_err();
        assert_eq!(code, Code::Internal);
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
        let parse = |t: &str| parse(t, Instant::now());
        // What the agent writes, each word once: `guest/load/check` has it write the same.
        let said = include_str!("../../../guest/load/check/answers.txt");
        let (run, words) = said.split_once("ok\n").unwrap();
        let all = parse(&format!("{run}ok\n"));
        let Ok(LoadPluginsResult::Loaded(l)) = all else {
            panic!("{all:?}")
        };
        assert_eq!(l.plugins[0].name, "LuckPerms");
        assert_eq!(
            (l.plugins[1].name.as_str(), l.plugins[1].version.as_str()),
            ("My_Plugin", "1.0 \"b\"")
        );
        // Each in one list alone.
        assert_eq!(l.problems, ["[LuckPerms] no database"]);
        let land = |plugin: &str, what: &str, beside: &[&str]| Unlike {
            plugin: plugin.into(),
            what: what.into(),
            beside: beside.iter().map(|&p| p.into()).collect(),
        };
        let both = [
            land("My_Plugin", "My_Plugin makes land", &["Shop"]),
            land("", "somebody makes land", &[]),
        ];
        assert_eq!(l.unlike, both);
        assert_eq!(
            (l.off, l.busy),
            (vec!["Shop".to_owned()], vec!["Shop".to_owned()])
        );
        let by = [("LuckPerms", "put+registered-alias"), ("My_Plugin", "declared")];
        let ext = Shared {
            command: "ext".into(),
            has: "My_Plugin".into(),
            of: by.map(|(p, how)| (p.into(), how.into())).into(),
        };
        assert_eq!(l.shared, [ext]);

        let mut words = words.split_inclusive('\n');
        let mut next = || parse(words.next().unwrap());
        let unable = next().unwrap_err();
        assert_eq!(unable, (Code::Unsupported, "this server takes no plugins".into()));
        assert_eq!(next(), Ok(about(Some("A"), "A needs B", false, true)), "refused");
        assert_eq!(next(), Ok(not_loaded("an alias is gone", true, true)), "failed");
        assert_eq!(
            next(),
            Ok(about(Some("A"), "A didn't enable", true, true)),
            "failed"
        );
        assert_eq!(next(), Ok(not_loaded("no memory", true, false)), "broken");
        assert_eq!(words.next(), None);
        for bad in [
            "\n",
            "loaded\tA\t1\n",
            "loaded\tA\nok\n",
            "unlike\tA makes land\nok\n",
            "shared\text\nok\n",
            "shared\text\tA\tA\nok\n",
            "what\nok\n",
            "loaded\tA\t1\nfine\n",
            "loaded\tA\t1\nok\nok\n",
        ] {
            let got = parse(bad).unwrap();
            let why = format!("the load agent answered {bad:?}");
            assert_eq!(got, not_loaded(&why, true, false));
        }
    }

    #[test]
    fn asks_the_agent_with_the_directory() {
        let d = tempfile::tempdir().unwrap();
        let socket = d.path().join("load.sock");
        let staging = Path::new("/srv/server/.propel/late-plugins");
        // Nobody listens: the server is as it was, unless there is none any more.
        let (code, why) = load(&socket, staging, TIMEOUT, runs_on).unwrap_err();
        assert_eq!(code, Code::Unsupported);
        assert!(why.starts_with("this server has no agent"), "{why}");
        let (code, why) = load(&socket, staging, TIMEOUT, |_| Some(3)).unwrap_err();
        assert_eq!(
            (code, why.as_str()),
            (Code::JavaNotRunning, "the JVM exited with 3")
        );

        let asked = load_agent(&socket, |dir| {
            assert_eq!(dir, Path::new("/srv/server/.propel/late-plugins"));
            "loaded\tA\t1\nok\n".into()
        });
        let l = load(&socket, staging, TIMEOUT, runs_on).unwrap();
        assert!(matches!(l, LoadPluginsResult::Loaded(l) if l.plugins.len() == 1));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);

        // One that breaks off has changed who knows what. If the JVM ended, that was the plugins.
        let at = |name: &str, answer: String, exit: Option<i32>| {
            let socket = d.path().join(name);
            load_agent(&socket, move |_| answer.clone());
            load(&socket, staging, TIMEOUT, |_| exit).unwrap()
        };
        let broke_off = not_loaded("the load agent broke off its answer", true, false);
        assert_eq!(at("silent", String::new(), None), broke_off);
        assert_eq!(at("half", "loaded\tA".into(), None), broke_off);
        assert_eq!(at("long", "x\n".repeat(MAX_ANSWER), None), broke_off);
        assert_eq!(
            at("exit", "loaded\tA".into(), Some(1)),
            not_loaded("the server exited with 1 as it loaded them", true, true)
        );

        // Never accepted, so never answered.
        let wedged = d.path().join("wedged");
        let _l = std::os::unix::net::UnixListener::bind(&wedged).unwrap();
        let late = load(&wedged, staging, Duration::from_millis(50), runs_on).unwrap();
        assert_eq!(
            late,
            not_loaded("the server wasn't done with them after 50ms", true, false)
        );
    }
}
