//! Test support (feature `testkit`, and this crate's own tests): a fake VM whose control and STEP
//! channels are the *real* guest servers ([`Guest::serve`], [`crate::step::serve`]) behind a
//! socket that speaks Firecracker v1.18's hybrid-vsock `CONNECT <port>` / `OK <port>` handshake.
//! Host-side tests (the vsock client, the CLI's debug commands) run against it on any Unix.

use crate::attach::Attach;
use crate::control::{Guest, Paths, Shutdown};
use crate::java::Java;
use crate::logstore::{LogStore, MAX_READ, ROTATE_AT};
use crate::mds::Mds;
use crate::reaper::{Mode, Reaper};
use crate::step::{Clock, StepSys};
use propel_proto::control::GuestMode;
use propel_proto::guest::{GuestServer, LaunchConfig, VSOCK_UDS};
use propel_proto::vsock::{
    CONTROL_PORT, STEP_PORT, decode_connect, encode_connect_reply, read_handshake_line,
};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn realtime_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// A temp dir, a log store in it and a not-yet-started [`Java`].
pub fn fake_java() -> (tempfile::TempDir, Arc<LogStore>, Java) {
    let d = tempfile::tempdir().unwrap();
    let logs = Arc::new(LogStore::create(&d.path().join("paper.out"), ROTATE_AT).unwrap());
    (d, logs, Java::new(Reaper::leaked(Mode::PerChild)))
}

/// Waits (up to 10 s) for a log line containing `needle`; its offset.
pub fn wait_for_line(logs: &LogStore, needle: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (lines, _) = logs.read(0, MAX_READ).unwrap();
        if let Some(l) = lines.iter().find(|l| l.text.contains(needle)) {
            return l.offset;
        }
        assert!(Instant::now() < deadline, "no line containing {needle:?}");
        logs.wait_beyond(logs.end(), Duration::from_millis(50));
    }
}

/// Where a test guest under `dir` keeps the metadata service's state file.
pub const MDS_STATE_FILE: &str = "metadata.json";

/// A renew agent on `socket` that gives each request `answer`'s; the requests it got. It ends as somebody
/// connects who asks for nothing ([`FakeVm`]'s end does).
pub fn renew_agent(
    socket: &Path,
    answer: impl Fn(&str) -> String + Send + 'static,
) -> Arc<Mutex<Vec<String>>> {
    let asked = Arc::<Mutex<Vec<String>>>::default();
    let l = UnixListener::bind(socket).unwrap();
    let got = asked.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let mut request = String::new();
            let _ = BufReader::new(&s).read_line(&mut request);
            if request.is_empty() {
                return;
            }
            let request = request.trim_end().to_owned();
            let line = answer(&request);
            got.lock().unwrap().push(request);
            let _ = s.write_all(line.as_bytes());
        }
    });
    asked
}

/// A load agent on `socket` that answers each request's directory with `answer`; how many it got. It ends as
/// [`renew_agent`] does.
pub fn load_agent(socket: &Path, answer: impl Fn(&Path) -> String + Send + 'static) -> Arc<AtomicU32> {
    let asked = Arc::new(AtomicU32::new(0));
    let l = UnixListener::bind(socket).unwrap();
    let n = asked.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let mut dir = String::new();
            let _ = BufReader::new(&s).read_line(&mut dir);
            if dir.is_empty() {
                return;
            }
            n.fetch_add(1, Ordering::SeqCst);
            let _ = s.write_all(answer(Path::new(dir.trim_end())).as_bytes());
        }
    });
    asked
}

/// Answers in `dir` for the JVM `pid` what `answer` says to each command ([`crate::attach`]); what it was
/// asked.
pub fn jvm(
    dir: &Path,
    pid: i32,
    answer: impl Fn(&str) -> String + Send + 'static,
) -> Arc<Mutex<Vec<String>>> {
    jvm_that(dir, pid, move |command, mut s| {
        let _ = s.write_all(answer(command).as_bytes());
    })
}

/// [`jvm`], which `does` what it does with each command and its connection.
pub fn jvm_that(
    dir: &Path,
    pid: i32,
    does: impl Fn(&str, &UnixStream) + Send + 'static,
) -> Arc<Mutex<Vec<String>>> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let l = UnixListener::bind(dir.join(format!(".java_pid{pid}"))).unwrap();
    let got = asked.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(s) = s else { return };
            let mut words = BufReader::new(&s)
                .split(0)
                .map(|w| String::from_utf8(w.unwrap()).unwrap());
            assert_eq!([words.next(), words.next()].map(Option::unwrap), ["1", "jcmd"]);
            let command = words.next().unwrap();
            assert_eq!([words.next(), words.next()].map(Option::unwrap), ["", ""]);
            got.lock().unwrap().push(command.clone());
            does(&command, &s);
        }
    });
    asked
}

/// A run-mode [`Guest`] whose files live under `dir`. Its metadata
/// service state is fresh (version 0) and written to `dir/`[`MDS_STATE_FILE`]. Nobody listens on its
/// `renew_socket` until [`renew_agent`], nor on its `load_socket` until [`load_agent`], nor for its JVM's
/// commands until [`jvm`].
pub fn guest(dir: &Path, logs: Arc<LogStore>, java: Arc<Java>, debug_exec: bool) -> Guest {
    let mut launch = LaunchConfig::new(vec!["-Xmx1G".into()]);
    launch.debug_exec = debug_exec;
    Guest {
        mode: GuestMode::Run,
        launch: Some(launch),
        logs,
        java,
        reaper: Reaper::leaked(Mode::PerChild),
        started: Instant::now(),
        paths: Paths {
            meminfo: dir.join("meminfo"),
            ov_upper: dir.join("upper"),
            drop_caches: dir.join("drop_caches"),
            compact_memory: dir.join("compact_memory"),
            reporting_order: dir.join("reporting_order"),
            attach: Attach {
                tmp: dir.to_path_buf(),
                proc: dir.join("proc"),
            },
            server_dir: dir.join("server"),
            renew_socket: dir.join("renew.sock"),
            load_socket: dir.join("load.sock"),
        },
        shutdown: Arc::new(Shutdown::default()),
        mds: Arc::new(Mds::new(Some(dir.join(MDS_STATE_FILE)))),
        watch: Arc::default(),
        loading: std::sync::Mutex::new(()),
        disk: Arc::new(crate::disk::Disk::of(dir.join("server"))),
        given_up: Mutex::default(),
    }
}

/// A guest clock: realtime is whatever STEP set (initially the host's minus an hour).
#[derive(Debug)]
pub struct FakeClock {
    pub rt: AtomicI64,
    pub lag_ns: i64,
    pub steps: AtomicU32,
}

impl StepSys for FakeClock {
    fn now_ns(&self, c: Clock) -> i64 {
        match c {
            Clock::Realtime => self.rt.load(Ordering::SeqCst),
            _ => 1_000,
        }
    }
    fn random16(&self) -> [u8; 16] {
        [7; 16]
    }
    fn inject(&self, _: &[u8]) -> std::result::Result<(), i32> {
        Ok(())
    }
    fn set_realtime(&self, ns: i64) -> std::result::Result<(), i32> {
        // The first step lands `lag_ns` late, as under nested virt [H f3]; the second is exact.
        let n = self.steps.fetch_add(1, Ordering::SeqCst);
        self.rt
            .store(if n == 0 { ns - self.lag_ns } else { ns }, Ordering::SeqCst);
        Ok(())
    }
    fn mark_ready(&self, _: i64) {}
}

/// A VM's stand-in. All that runs in it, and what the host has open to it, ends when it is dropped: tests start
/// hundreds of them in one process, which may only have so many files open, on a Mac above all.
pub struct FakeVm {
    pub dir: tempfile::TempDir,
    pub uds: PathBuf,
    pub guest: Arc<Guest>,
    pub clock: Arc<FakeClock>,
    /// The guest's metadata service state (the same as `guest.mds`): what the host pushed with
    /// `mds_set`, for host-side tests to assert on ([`Mds::snapshot`]).
    pub mds: Arc<Mds>,
    /// The host's connections to it.
    pub connections: Connections,
}

impl Drop for FakeVm {
    fn drop(&mut self) {
        let _ = self.guest.java.console("stop");
        let paths = &self.guest.paths;
        for listens in [&self.uds, &paths.renew_socket, &paths.load_socket] {
            drop(UnixStream::connect(listens));
        }
        self.connections.cut();
    }
}

/// What a host has open to a [`FakeVm`].
#[derive(Debug, Clone, Default)]
pub struct Connections(Arc<Mutex<Vec<UnixStream>>>);

impl Connections {
    /// Breaks them off, as the VM's death does.
    pub fn cut(&self) {
        for s in self.0.lock().unwrap().drain(..) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// The stand-in server: prints Paper's Done line, answers each console line with the real
/// LuckPerms line (for `lp …`) or an echo, and exits 0 on `stop`. It sprints and saves as Paper does.
/// A file in its directory changes that: with `no-ticks` it knows neither command (Folia), with `stuck`
/// its sprint ends only when it is stopped, and with `silent` it answers none of them, nor `list`. With `hung`
/// Paper's watchdog says so instead of the last, and with `own-list` a plugin does it its own way.
const SERVER: &str = r#"echo "[12:00:00 INFO]: Done (1.0s)! For help, type \"help\""
while read -r l; do
  case "$l" in
    lp*) cat "$LP_LINE" ;;
    stop) exit 0 ;;
    quiet) ;;
    list)
      if [ -e silent ]; then :
      elif [ -e hung ]; then echo "[12:00:01 ERROR]: The server has not responded for 10 seconds! Creating thread dump"
      elif [ -e own-list ]; then echo "[12:00:01 INFO]: Niemand da"
      else echo "[12:00:01 INFO]: There are 0 of a max of 20 players online: "; fi ;;
    late) sleep 0.6; echo "[12:00:01 INFO]: late" ;;
    tick\ sprint*|save-all*)
      ended="[12:00:01 INFO]: Sprint completed with 5000 ticks per second, or 0.2 ms per tick"
      if [ -e silent ]; then :
      elif [ -e no-ticks ]; then echo "[12:00:01 INFO]: Unknown or incomplete command. See below for error"
      elif [ "$l" = "save-all flush" ]; then echo "[12:00:01 INFO]: Saved the game"
      elif [ "$l" != "tick sprint stop" ]; then
        echo "[12:00:01 INFO]: The game is sprinting"
        [ -e stuck ] || echo "$ended"
      elif [ -e stuck ]; then echo "$ended"; echo "[12:00:01 INFO]: Interrupted the current tick sprint"
      else echo "[12:00:01 INFO]: No tick sprint in progress"; fi ;;
    crlf) printf '[12:00:01 INFO]: crlf\r\n\377\376\n' ;;
    *) echo "[12:00:01 INFO]: > $l"; echo "[12:00:01 INFO]: second" ;;
  esac
done"#;

impl std::fmt::Debug for FakeVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeVm")
            .field("uds", &self.uds)
            .finish_non_exhaustive()
    }
}

/// Spawns the fake VM. `refuse_first` connections are closed before `OK`, as Firecracker does
/// while no guest listener exists. Its JVM takes no commands until [`jvm`] answers for it.
pub fn fake_vm(lag_ns: i64, refuse_first: u32, debug_exec: bool, lp_line: &str) -> FakeVm {
    fake_vm_that(lag_ns, refuse_first, debug_exec, lp_line, |_| ())
}

/// One whose server, vanilla's, has its world on a volume.
pub fn fake_vm_with_a_volume() -> FakeVm {
    fake_vm_that(0, 0, false, "", |g| {
        std::fs::create_dir(&g.paths.server_dir).unwrap();
        g.mode = GuestMode::Durable;
        g.launch.as_mut().unwrap().server = GuestServer::Vanilla;
    })
}

/// [`fake_vm`], whose guest `is` something else.
fn fake_vm_that(
    lag_ns: i64,
    refuse_first: u32,
    debug_exec: bool,
    lp_line: &str,
    is: impl FnOnce(&mut Guest),
) -> FakeVm {
    let (d, logs, java) = fake_java();
    let uds = d.path().join(VSOCK_UDS);
    let lp = d.path().join("lp.log");
    std::fs::write(&lp, lp_line).unwrap();
    let java = Arc::new(java);
    // `Java` clears the environment, so hand the fixture path in through argv.
    let script = SERVER.replace("$LP_LINE", &lp.display().to_string());
    java.start(&["sh".into(), "-c".into(), script], d.path(), logs.clone())
        .unwrap();
    // Like the real boot: console lines are sent once the server is up.
    wait_for_line(&logs, "Done (");
    let mut guest = guest(d.path(), logs, java, debug_exec);
    is(&mut guest);
    let guest = Arc::new(guest);
    let clock = Arc::new(FakeClock {
        rt: AtomicI64::new(realtime_ns() - 3_600_000_000_000),
        lag_ns,
        steps: AtomicU32::new(0),
    });
    let l = UnixListener::bind(&uds).unwrap();
    let (g, c) = (guest.clone(), clock.clone());
    let connections = Connections::default();
    let open = connections.clone();
    std::thread::spawn(move || {
        let mut refused = 0;
        for s in l.incoming() {
            let Ok(mut s) = s else { return };
            let Ok(Some(line)) = read_handshake_line(&mut s) else {
                return; // nobody asks for anything: the VM's end
            };
            if refused < refuse_first {
                refused += 1;
                continue; // dropped: Firecracker's "no listener" behaviour
            }
            let port = decode_connect(&line).unwrap();
            if s.write_all(encode_connect_reply(1 << 30).as_bytes()).is_err() {
                continue; // this one waited no longer: the VM lives on for the next
            }
            let (g, c) = (g.clone(), c.clone());
            let ours = s.try_clone().unwrap();
            open.0.lock().unwrap().push(s.try_clone().unwrap());
            std::thread::spawn(move || {
                match port {
                    CONTROL_PORT => {
                        let _ = g.serve(s);
                    }
                    STEP_PORT => {
                        let _ = crate::step::serve(s, &*c);
                    }
                    _ => {}
                }
                // Dropping it isn't enough, as there is another one.
                let _ = ours.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    let mds = guest.mds.clone();
    FakeVm {
        dir: d,
        uds,
        guest,
        clock,
        mds,
        connections,
    }
}
