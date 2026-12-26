//! Cold boot of a server image: `propel-engine debug boot`, and the bake and boot steps of `build`
//! (spec §5.4).
//!
//! The portable half — image sizing, the `mke2fs` call, server-dir and argument checks, `Done (`
//! detection, log tails and failure classification — is here and unit-tested. [`host`] runs a
//! real boot: slot → forwarder (starting) → the VM (on Linux cgroup → `fc-spawner` → API calls, on macOS a
//! `vm-host` process) → control hello → ready (`Done (` + a real SLP; without that line, what [`signs`] goes by) →
//! forwarder live. It needs KVM and root, or a Mac, so `kvm-it.yml` and `tests/it/mac.py` cover it.

use crate::PropelError;
use crate::console::strip_ansi;
use propel_proto::guest::{self, GAME_PORT, GuestMode, LAUNCH_PATH, LaunchConfig};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Paper's ready line: `Done (12.345s)! For help, type "help"`.
pub const DONE_MARKER: &str = "Done (";
/// A bake's server drive: tree + 2 GiB for Paperclip's patch output and the first world (§5.4).
pub const BAKE_HEADROOM_MIB: u64 = 2048;
/// A run boot's server drive is read-only (writes go to the tmpfs overlay): tree + slack.
pub const RUN_HEADROOM_MIB: u64 = 64;
/// What a ready boot reports, in its instance directory.
pub const STATE_FILE: &str = "state.json";
/// Lines of `fc.log`, `serial.log` and the Paper log kept for a failure report (§3.2).
pub const TAIL_LINES: usize = 200;
/// How much of a log file's end [`tail`] reads: [`TAIL_LINES`] of up to 1 KiB each.
const TAIL_BYTES: u64 = 200 << 10;
pub const SERVER_LABEL: &str = "propel-server";
/// ext4 lists a directory by the hashes of its names, and Paper starts plugins that don't name each
/// other in that order. With one seed for all images, the same files give the same server each time;
/// `mke2fs` by itself draws another one for each.
pub const SERVER_HASH_SEED: &str = "5e1f0c3a-7b52-4d86-9a4e-c2d1b7f3806d";

/// Server image size in MiB for a tree of `tree_bytes`.
pub fn image_mib(tree_bytes: u64, mode: GuestMode) -> u64 {
    let headroom = match mode {
        GuestMode::Bake => BAKE_HEADROOM_MIB,
        GuestMode::Run | GuestMode::Durable => RUN_HEADROOM_MIB,
    };
    crate::tool::image_mib(tree_bytes, headroom)
}

/// How `mke2fs` makes a server's image: no reserved blocks, its directories always in the same order.
pub fn mke2fs_options() -> Vec<String> {
    let extended = format!(
        "{},hash_seed={SERVER_HASH_SEED}",
        crate::assets::rootfs::MKE2FS_EXTENDED
    );
    [
        "-q",
        "-F",
        "-t",
        "ext4",
        "-L",
        SERVER_LABEL,
        "-m",
        "0",
        "-E",
        &extended,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Extra guest ports for an ad-hoc boot, by the recipe's rules.
pub fn check_extra_ports(ports: &[u16]) -> crate::Result<()> {
    let p = crate::recipe::port_problems(ports);
    if p.is_empty() {
        Ok(())
    } else {
        Err(PropelError::InvalidArgument(format!("--port: {}", p.join("; "))))
    }
}

/// Extra JVM arguments for an ad-hoc boot, by the recipe's rules (§4.2).
pub fn check_java_args(args: &[String]) -> crate::Result<()> {
    let p: Vec<String> = args
        .iter()
        .filter_map(|a| crate::recipe::java_arg_problem(a).map(|why| format!("{a:?}: {why}")))
        .collect();
    if p.is_empty() {
        Ok(())
    } else {
        Err(PropelError::InvalidArgument(format!(
            "--java-arg {}",
            p.join("; ")
        )))
    }
}

/// Checks a server directory before it becomes an image: the jar exists, a Minecraft server's
/// EULA is accepted (Paper exits at once otherwise, which would look like a boot failure;
/// Velocity is a proxy and has none), and Paper listens on the game port (the slot forwards
/// nothing else).
pub fn check_server_dir(dir: &Path, launch: &LaunchConfig) -> crate::Result<()> {
    for f in launch.start_files() {
        let jar = dir.join(f);
        if !jar.is_file() {
            return Err(PropelError::InvalidArgument(format!(
                "{} is missing",
                jar.display()
            )));
        }
    }
    let eula = std::fs::read_to_string(dir.join("eula.txt")).unwrap_or_default();
    let proxy = launch.server == propel_proto::guest::GuestServer::Velocity;
    if !proxy && !eula.lines().any(|l| l.trim() == "eula=true") {
        return Err(PropelError::InvalidArgument(format!(
            "{} must contain `eula=true` (https://aka.ms/MinecraftEULA)",
            dir.join("eula.txt").display()
        )));
    }
    let props = std::fs::read_to_string(dir.join("server.properties")).unwrap_or_default();
    let key = crate::recipe::SERVER_PORT;
    if let Some(port) = props.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_owned())
    }) && port != GAME_PORT.to_string()
    {
        return Err(PropelError::InvalidArgument(format!(
            "{}: {key}={port}, but the guest's game port is always {GAME_PORT}",
            dir.join("server.properties").display()
        )));
    }
    Ok(())
}

/// Copies `src` into the empty `staging` dir (`cp -a`, so symlinks and modes survive) and adds
/// `.propel/launch.json`.
pub fn stage_server(src: &Path, staging: &Path, launch: &LaunchConfig) -> crate::Result<()> {
    std::fs::create_dir_all(staging).map_err(|e| PropelError::io("create", staging, e))?;
    let from = format!("{}/.", src.display());
    crate::tool::run(
        Path::new("cp"),
        &["-a".into(), from, staging.display().to_string()],
        &[0],
    )?;
    let path = staging.join(LAUNCH_PATH);
    let dir = path.parent().expect("LAUNCH_PATH has a parent");
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    crate::fsx::write_atomic(&path, &launch.to_json(), 0o644)
}

/// Builds the server drive for `mode` from a server directory; returns its size in MiB. The
/// staging copy lives next to `img` and is removed afterwards.
pub fn build_server_image(
    src: &Path,
    img: &Path,
    mode: GuestMode,
    launch: &LaunchConfig,
) -> crate::Result<u64> {
    launch
        .validate()
        .map_err(|e| PropelError::InvalidArgument(e.to_string()))?;
    check_server_dir(src, launch)?;
    crate::tool::e2fsprogs("mke2fs")?;
    let staging = img.with_extension("staging");
    let _ = std::fs::remove_dir_all(&staging);
    let r = (|| {
        stage_server(src, &staging, launch)?;
        let size = image_mib(crate::assets::rootfs::tree_bytes(&staging)?, mode);
        crate::tool::mke2fs(&mke2fs_options(), &staging, img, size)?;
        Ok(size)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    r
}

/// `e2fsck -fy` after a bake: 0 (clean) or 1 (fixed) pass, anything else fails.
pub fn fsck(img: &Path) -> crate::Result<i32> {
    let out = crate::tool::e2fs("e2fsck", &["-fy".into(), img.display().to_string()], &[0, 1])?;
    Ok(out.status.code().unwrap_or_default())
}

/// The launch config a server image carries (`/.propel/launch.json`), read without mounting.
pub fn read_launch(img: &Path) -> crate::Result<LaunchConfig> {
    let out = crate::tool::e2fs(
        "debugfs",
        &[
            "-R".into(),
            format!("cat /{LAUNCH_PATH}"),
            img.display().to_string(),
        ],
        &[0],
    )?;
    // debugfs reports a missing file on stderr and still exits 0.
    LaunchConfig::parse(&out.stdout).map_err(|e| {
        PropelError::InvalidArgument(format!(
            "{} has no valid /{LAUNCH_PATH} ({e}): {}",
            img.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    })
}

/// Paper's startup time from its `Done (` line (ANSI stripped), in seconds.
pub fn done_secs(line: &str) -> Option<f64> {
    let plain = strip_ansi(line);
    let rest = &plain[plain.find(DONE_MARKER)? + DONE_MARKER.len()..];
    let (num, tail) = rest.split_once(')')?;
    if !tail.starts_with('!') {
        return None;
    }
    num.strip_suffix('s')?.parse().ok()
}

/// The last `n` lines of a file (lossy UTF-8; missing file → empty). Only the file's last
/// [`TAIL_BYTES`] are read, so a runaway serial log costs no more than a short one.
pub fn tail(path: &Path, n: usize) -> Vec<String> {
    tail_within(path, n, TAIL_BYTES)
}

fn tail_within(path: &Path, n: usize, max_bytes: u64) -> Vec<String> {
    let mut buf = Vec::new();
    let Ok(mut f) = std::fs::File::open(path) else {
        return vec![];
    };
    let len = f.metadata().map_or(0, |m| m.len());
    let start = len.saturating_sub(max_bytes);
    if f.seek(SeekFrom::Start(start)).is_err() || f.take(max_bytes).read_to_end(&mut buf).is_err() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        // The first line was cut by the window.
        lines.remove(0);
    }
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| (*l).to_owned())
        .collect()
}

/// Removes an instance directory's sockets once its VM is gone, so [`find_instance_dir`] (which
/// looks for `v.sock`) never picks a kept directory of a dead instance.
pub fn retire_sockets(dir: &Path) {
    for s in [crate::fc::config::VSOCK_UDS, crate::fc::config::API_SOCK] {
        let _ = std::fs::remove_file(dir.join(s));
    }
}

/// What to do about too little memory.
const MORE_MEMORY: &str = "set a larger `memory_mib` under [vm] in propel.toml";
const MORE_HEAP: &str = " (or `heap` under [java], if you set it)";

/// What followed `said` on a VM's console (`serial`), the last time since its server was up. The server's own
/// words, which the guest repeats there at its end, don't count.
fn since_up<'a>(serial: &'a [String], said: &str) -> Option<&'a str> {
    serial
        .iter()
        .rev()
        .filter(|l| !l.starts_with("[server] "))
        .take_while(|l| !l.ends_with(guest::IS_UP))
        .find_map(|l| l.split_once(said).map(|(_, had)| had.trim_end()))
}

/// Why the server ended, if its VM's console (`serial`) says that it was for lack of memory
/// ([`guest::OUT_OF_MEMORY`]), and what to do about it.
fn out_of_memory(serial: &[String]) -> Option<String> {
    let had = since_up(serial, guest::OUT_OF_MEMORY)?;
    let heap = if had.starts_with(guest::HEAP_FULL) {
        MORE_HEAP
    } else {
        ""
    };
    Some(format!("{}{had}; {MORE_MEMORY}{heap}", guest::OUT_OF_MEMORY))
}

/// What to add to the reason of a server that failed as it started, when its heap had been full
/// ([`guest::HEAP_NOTE`]) or its VM short of memory ([`guest::SHORT_NOTE`]) before: it may have run on.
fn lacked_before(serial: &[String]) -> Option<String> {
    let heap = since_up(serial, guest::HEAP_NOTE).and_then(|had| had.strip_suffix(" is full"));
    if let Some(had) = heap {
        return Some(format!(" ({had} was full before that; {MORE_MEMORY}{MORE_HEAP})"));
    }
    since_up(serial, guest::SHORT_NOTE)?;
    Some(format!(
        " (the server was short of memory before that; {MORE_MEMORY})"
    ))
}

/// Whether the server lacked memory, says `e` that a step before its snapshot failed with: as the reason, or
/// before it.
pub fn lacked_memory(e: &PropelError) -> bool {
    // Whichever it was, it comes with what to do about it.
    says_more_memory(&e.to_string())
}

/// Whether `e` tells its reader to give the server more memory. Not all that does counts as a lack of it in a
/// build ([`lacked_memory`]): what a warmup command didn't get may be missing for another reason.
pub fn asks_for_memory(e: &PropelError) -> bool {
    let last = match e {
        PropelError::ExpectNotMatched { lines, .. } => lines.last(),
        _ => None,
    };
    lacked_memory(e) || last.is_some_and(|l| says_more_memory(l))
}

/// The same of a sentence that has such an error in it.
pub fn says_more_memory(sentence: &str) -> bool {
    sentence.contains(MORE_MEMORY)
}

/// Whether `e` says that the server ended for lack of memory, and not only that it had lacked some.
pub fn ended_for_memory(e: &PropelError) -> bool {
    matches!(e, PropelError::BootFailed { message, .. } if message.starts_with(guest::OUT_OF_MEMORY))
}

/// Whether the server of the VM in `dir`, which runs, has lacked memory by now.
pub fn has_lacked(dir: &Path) -> bool {
    lacked_before(&tail(&dir.join(crate::fc::config::SERIAL_LOG), TAIL_LINES)).is_some()
}

/// The code that the server exited with, if its VM's console (`serial`) says so ([`guest::JVM_EXITED`]).
fn exit_code(serial: &[String]) -> Option<i32> {
    since_up(serial, guest::JVM_EXITED)?.parse().ok()
}

/// How long a server's end may take to show on its console.
const LAST_WORDS: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 1 });

/// `e` of a step before the snapshot, in a VM in `dir` that had booted: that its server lacked memory or
/// just exited, if that is behind it, with its last lines. `e` stays what it is where the server runs on, and
/// where it only lacked memory before.
pub fn explained(e: PropelError, dir: &Path) -> PropelError {
    explain(e, dir, Some("the snapshot"))
}

/// [`explained`] for the `e` of a server that wasn't ready yet.
pub fn explained_start(e: PropelError, dir: &Path) -> PropelError {
    explain(e, dir, Some("it was ready"))
}

/// [`explained`] for an `e` that says itself that the server exited.
pub fn explained_exit(e: PropelError, dir: &Path) -> PropelError {
    explain(e, dir, None)
}

/// [`explained`] for the `e` of a build's first start of a server, which is stopped at its end.
pub fn explained_first_start(e: PropelError, dir: &Path) -> PropelError {
    explain(e, dir, Some("the end of its first start"))
}

/// That it exited is told as before `what`, if at all.
fn explain(e: PropelError, dir: &Path, what: Option<&str>) -> PropelError {
    if is_of_the_machine(&e) || stop_requested() {
        return e;
    }
    let serial = dir.join(crate::fc::config::SERIAL_LOG);
    let until = std::time::Instant::now() + LAST_WORDS;
    loop {
        let console = tail(&serial, TAIL_LINES);
        let over = std::time::Instant::now() >= until;
        // Why it exited comes after that it did, and so do its last lines.
        let exited = what.filter(|_| over).zip(exit_code(&console));
        if out_of_memory(&console).is_some() || exited.is_some() {
            let (mut message, mut paper) = match &e {
                PropelError::BootFailed { message, log_tail } => (message.clone(), log_tail.clone()),
                e => (e.to_string(), vec![]),
            };
            if let Some((what, code)) = exited {
                message = format!("the server exited with {code} before {what}: {message}");
            }
            // One from `failure` has them all, of which the VM's may have grown since.
            paper.retain(|l| !l.starts_with("fc: ") && !l.starts_with("serial: "));
            for l in &mut paper {
                *l = l.strip_prefix(OF_SERVER).unwrap_or(l).to_owned();
            }
            return boot_failure(message, dir, &paper);
        }
        if over {
            return with_note(e, &console);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `e` with what [`lacked_before`] says, unless it says so already.
fn with_note(mut e: PropelError, serial: &[String]) -> PropelError {
    if let Some(note) = lacked_before(serial) {
        match &mut e {
            PropelError::BootFailed { message: to, .. }
            | PropelError::Internal(to)
            | PropelError::Timeout { what: to, .. }
                if !to.ends_with(&note) =>
            {
                to.push_str(&note);
            }
            PropelError::ExpectNotMatched { lines, .. } => lines.push(note.trim_start().to_owned()),
            _ => {}
        }
    }
    e
}

/// A boot failure with the Firecracker and serial logs' tails; `KVM_EXIT_FAIL_ENTRY` (runner
/// images #15441) is the retryable `infra_kvm_entry_failed`. A server that ended for lack of memory is told
/// so, whatever was thought of it; one that only lacked some before, beside the `message`.
pub fn boot_failure(message: String, dir: &Path, paper_tail: &[String]) -> PropelError {
    failure(message, dir, paper_tail, reason)
}

/// Whether `message` says that the host's kernel ended the VM. It is then the machine that lacked memory, and
/// nothing on the VM's console is about that: a larger `memory_mib` would make it worse.
fn of_the_machine(message: &str) -> bool {
    message.starts_with(crate::oom::ENDED)
}

/// Whether `e` says that ([`of_the_machine`]).
pub(crate) fn is_of_the_machine(e: &PropelError) -> bool {
    matches!(e, PropelError::BootFailed { message, .. } if of_the_machine(message))
}

/// Why a server ended whose VM's console is `serial`: `message`, unless that says better.
fn reason(message: String, serial: &[String]) -> String {
    if of_the_machine(&message) {
        return message;
    }
    let note = lacked_before(serial).filter(|note| !message.ends_with(note));
    out_of_memory(serial).unwrap_or_else(|| message + note.as_deref().unwrap_or_default())
}

/// [`boot_failure`] for a reason that is known: the `message` stays as it is.
pub fn known_failure(message: String, dir: &Path, paper_tail: &[String]) -> PropelError {
    failure(message, dir, paper_tail, |message, _| message)
}

/// [`boot_failure`] of a VM whose files are gone, of which the tails of its console (`serial`) and of the
/// server's log are left.
pub fn failure_after(message: String, serial: Vec<String>, paper_tail: &[String]) -> PropelError {
    with_logs(reason(message, &serial), vec![], serial, paper_tail)
}

fn failure(
    message: String,
    dir: &Path,
    paper_tail: &[String],
    explain: impl FnOnce(String, &[String]) -> String,
) -> PropelError {
    let fc = tail(&dir.join(crate::fc::config::FC_LOG), TAIL_LINES);
    if fc.iter().any(|l| l.contains("KVM_EXIT_FAIL_ENTRY")) {
        return PropelError::InfraKvmEntryFailed {
            message: format!("{message}: Firecracker reported KVM_EXIT_FAIL_ENTRY"),
        };
    }
    let serial = tail(&dir.join(crate::fc::config::SERIAL_LOG), TAIL_LINES);
    with_logs(explain(message, &serial), fc, serial, paper_tail)
}

fn with_logs(message: String, fc: Vec<String>, serial: Vec<String>, paper_tail: &[String]) -> PropelError {
    let mut log_tail: Vec<String> = fc.into_iter().map(|l| format!("fc: {l}")).collect();
    log_tail.extend(serial.into_iter().map(|l| format!("serial: {l}")));
    log_tail.extend(paper_tail.iter().map(|l| format!("{OF_SERVER}{}", strip_ansi(l))));
    PropelError::BootFailed { message, log_tail }
}

/// What a line of the server's own log begins with in a [`failure`]'s, beside those of its VM.
pub const OF_SERVER: &str = "paper: ";

const DEBUG_VM: &str = "dbg-";

/// Whether `id` is a debug boot's ([`debug_instance_id`]).
pub fn is_debug_id(id: &str) -> bool {
    id.strip_prefix(DEBUG_VM)
        .and_then(|n| n.split_once('-'))
        .is_some_and(|(pid, ms)| pid.parse::<u32>().is_ok() && ms.parse::<u128>().is_ok())
}

/// A unique id for a debug boot: `dbg-<pid>-<unix ms>`.
pub fn debug_instance_id() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("{DEBUG_VM}{}-{ms}", std::process::id())
}

/// The instance directory to talk to: `explicit`, else the only one under `root`.
pub fn find_instance_dir(root: &Path, explicit: Option<&Path>) -> crate::Result<PathBuf> {
    if let Some(p) = explicit {
        return if p.join(crate::fc::config::VSOCK_UDS).exists() {
            Ok(p.to_path_buf())
        } else {
            Err(PropelError::NotFound {
                kind: "instance".into(),
                id: format!("{} (no {})", p.display(), crate::fc::config::VSOCK_UDS),
            })
        };
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.join(crate::fc::config::VSOCK_UDS).exists())
                .collect()
        })
        .unwrap_or_default();
    dirs.sort();
    match dirs.len() {
        1 => Ok(dirs.remove(0)),
        0 => Err(PropelError::NotFound {
            kind: "instance".into(),
            id: format!("any running instance under {}", root.display()),
        }),
        n => Err(PropelError::InvalidArgument(format!(
            "{n} instances under {}: pass --instance DIR",
            root.display()
        ))),
    }
}

/// Timings of a cold boot, in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Timings {
    /// Slot, forwarder and cgroup setup.
    pub prepare_ms: f64,
    /// Fork → the API socket accepts.
    pub spawn_ms: f64,
    /// Every configuration call.
    pub configure_ms: f64,
    pub instance_start_ms: f64,
    /// `InstanceStart` → the control channel's `hello`.
    pub guest_hello_ms: f64,
    /// `InstanceStart` → the `Done (` line.
    pub done_ms: Option<f64>,
    /// `InstanceStart` → the first good SLP on the direct address.
    pub slp_ms: Option<f64>,
    /// Fork → ready: the cold boot time.
    pub boot_ms: f64,
    pub total_ms: f64,
}

/// `d` in milliseconds, rounded to the microsecond.
pub fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e6).round() / 1e3
}

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A SIGINT/SIGTERM that a daemon got ([`catch_early_stop`]).
static EARLY_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Routes SIGINT and SIGTERM to [`stop_requested`] (the handler only sets a flag), so a held
/// boot or a log follow ends cleanly. Not for a daemon ([`catch_early_stop`]).
pub fn install_stop_signals() {
    // On Windows, Ctrl-C ends the process (nothing there holds a VM).
    #[cfg(unix)]
    {
        extern "C" fn on_stop(_: libc::c_int) {
            STOP.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        on_stop_signals(on_stop);
    }
}

/// Notes a SIGINT or SIGTERM for [`stopped_early`], until a daemon that starts listens for them itself.
/// It must not count as [`stop_requested`]: every VM ends on that, and a daemon's shutdown saves the worlds
/// first. As tokio's handlers call the one before them, that goes for every later signal as well.
pub fn catch_early_stop() {
    #[cfg(unix)]
    {
        extern "C" fn on_stop(_: libc::c_int) {
            EARLY_STOP.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        on_stop_signals(on_stop);
    }
}

/// A SIGINT or SIGTERM came since [`catch_early_stop`].
pub fn stopped_early() -> bool {
    EARLY_STOP.load(std::sync::atomic::Ordering::SeqCst)
}

/// `handler` has to be async-signal-safe.
#[cfg(unix)]
fn on_stop_signals(handler: extern "C" fn(libc::c_int)) {
    // SAFETY: a plain sigaction with an async-signal-safe handler.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        libc::sigemptyset(&raw mut sa.sa_mask);
        libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
    }
}

thread_local! {
    /// The cancel flags of the operations this thread runs, one within the other ([`with_cancel`]): a
    /// daemon build whose client went away, an instance being killed, its hibernate called off.
    static CANCEL: std::cell::RefCell<Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` with `flag` as this thread's cancel flag: every [`stop_checkpoint`] (and every
/// [`stop_requested`] poll) in it fails once the flag is set, as it would on SIGTERM, or once that of
/// an operation around it is.
pub fn with_cancel<T>(flag: std::sync::Arc<std::sync::atomic::AtomicBool>, f: impl FnOnce() -> T) -> T {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            CANCEL.with(|c| c.borrow_mut().pop());
        }
    }
    CANCEL.with(|c| c.borrow_mut().push(flag));
    let _pop = Pop;
    f()
}

/// This thread's cancel flag ([`with_cancel`]), or a new one that nothing sets: what a nested
/// operation runs under so that it is cancelled with its caller.
pub fn current_cancel() -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    CANCEL.with(|c| c.borrow().last().cloned()).unwrap_or_default()
}

/// This thread's operation was cancelled ([`with_cancel`]).
pub fn cancelled() -> bool {
    CANCEL.with(|c| {
        c.borrow()
            .iter()
            .any(|f| f.load(std::sync::atomic::Ordering::SeqCst))
    })
}

/// How the message of a boot begins that wasn't ready by its deadline.
const NOT_IN_TIME: &str = "not ready in time";

/// Whether `e` says no more than that something took longer than it may, as it does on a busy host.
pub fn took_too_long(e: &crate::PropelError) -> bool {
    match e {
        crate::PropelError::BootFailed { message, .. } => message.starts_with(NOT_IN_TIME),
        e => e.code() == propel_proto::ErrorCode::Timeout,
    }
}

/// Asks every long operation in this process to stop, as SIGINT/SIGTERM does (the daemon's
/// shutdown).
pub fn request_stop() {
    crate::bell::raise(&STOP);
}

/// A SIGINT/SIGTERM (or [`request_stop`]) arrived, or this thread's operation was cancelled.
pub fn stop_requested() -> bool {
    STOP.load(std::sync::atomic::Ordering::SeqCst) || cancelled()
}

/// The error of a long operation that a SIGINT/SIGTERM or a cancel ended `what` (e.g. "before
/// the bake").
pub fn stopped(what: &str) -> crate::PropelError {
    crate::PropelError::BootFailed {
        message: stop_message(what),
        log_tail: Vec::new(),
    }
}

/// `stopped by SIGINT/SIGTERM <what>`, or `stopped (cancelled) <what>`.
pub fn stop_message(what: &str) -> String {
    let by = if STOP.load(std::sync::atomic::Ordering::SeqCst) {
        "by SIGINT/SIGTERM"
    } else {
        "(cancelled)"
    };
    format!("stopped {by} {what}")
}

/// Fails with [`stopped`] once a stop was requested: a checkpoint between long steps.
pub fn stop_checkpoint(what: &str) -> crate::Result<()> {
    if stop_requested() {
        Err(stopped(what))
    } else {
        Ok(())
    }
}

/// Hands a pooled slot back, with its forwarder (idle).
pub type SlotRelease = Box<dyn FnOnce(Option<crate::net::forward::Forwarder>) + Send>;

#[cfg(unix)]
pub mod host;
#[cfg(unix)]
mod server_log;
pub mod signs;

#[cfg(test)]
mod tests;
