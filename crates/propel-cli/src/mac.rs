//! Propel on a Mac (spec §5.5): the daemon runs on the Mac itself, as its user, and every server in a
//! microVM of its own (Hypervisor.framework), once `propel-engine setup` has installed what those run
//! ([`installed`]).
//!
//! Nothing starts it at login. A command that finds none starts it
//! ([`Client`]'s session daemon: `serve --session --idle-exit`), which takes a fraction of a second, and
//! it ends by itself once unused. What it knows is on disk: the next one goes on from there.
//!
//! A daemon outlives the command that started it, so it may be of another build than this one, after an
//! upgrade. [`connect`] settles that ([`crate::handshake`]). Whether it is idle it decides itself
//! ([`propel_core::daemon::listen::END_IF_UNUSED`]). The runtime assets are of the build that installed
//! them, too, and those it starts its servers with stay the same for as long as it runs: this build's are
//! installed before the next one starts.

use crate::cli::BackendArg;
use crate::client::{Client, STOP_WAIT};
use crate::ctx::Ctx;
use crate::handshake::{Policy, Verdict, busy_of};
use crate::host::Assets;
use propel_core::assets::AssetStore;
use propel_core::assets::installed::InstalledAssets;
use propel_core::daemon::listen::SOCKET_FILE;
use propel_core::doctor::{Check, DoctorReport, Status};
use propel_core::fsx::FileLock;
use propel_core::manifest::Arch;
use propel_core::store::{DaemonLock, Store};
use propel_core::{PropelError, Result};
use propel_proto::api::{BackendId, Health};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The build a daemon must be of.
const BUILD: &str = env!("PROPEL_BUILD_ID_RESOLVED");
/// A daemon that ends may cut off who asks it, or on macOS leave them without a word: for this long,
/// whether there is another by then is looked at.
const SUCCESSOR: Duration = Duration::from_secs(2);
/// How long a daemon that is asked to end if it is unused has, before one that still listens is taken to be
/// in use.
#[cfg(target_os = "macos")]
const DECIDES_WITHIN: Duration =
    propel_core::daemon::listen::END_IF_UNUSED_WITHIN.saturating_add(Duration::from_millis(700));

/// Whether Propel is set up on this Mac: `setup` leaves the record of what it installed under `home`.
pub fn installed(home: &Path) -> bool {
    cfg!(target_os = "macos") && AssetStore::new(home).installed_lock_for(BackendId::Hvf).is_file()
}

/// Refuses where a Mac's daemon would have nothing to run servers with: Propel was never set up in
/// `store`'s home, or another command has uninstalled it meanwhile.
pub fn set_up(store: &Store) -> Result<()> {
    if !cfg!(target_os = "macos") || installed(&store.home) {
        return Ok(());
    }
    Err(PropelError::DaemonUnreachable {
        host: format!("unix:{}", store.run.join(SOCKET_FILE).display()),
        message: "Propel isn't set up on this Mac: run `propel-engine setup`".into(),
    })
}

/// Refuses a `--backend` other than a Mac's own.
pub fn has_backend(arg: BackendArg) -> Result<()> {
    match arg {
        BackendArg::Auto | BackendArg::Hvf => Ok(()),
        BackendArg::Firecracker | BackendArg::Gvisor => Err(PropelError::EnvUnsupported {
            message: "Firecracker and gVisor need Linux; on macOS Propel runs its own microVMs".into(),
            remedy: Some("leave --backend out, or use hvf".into()),
        }),
    }
}

/// The Linux VM that earlier versions ran the daemon in, with Lima. Nothing uses or removes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OldVm {
    pub path: PathBuf,
    /// The command that removes it, and all else of those versions.
    pub remove: String,
}

impl OldVm {
    /// The one under `home`, if its directory is there. (Lima may be gone, so it isn't asked.)
    pub fn find(home: &Path) -> Option<OldVm> {
        const NAME: &str = "propel-vm";
        let lima = home.join("lima");
        let path = lima.join(NAME);
        let word = |p: &Path| {
            let p = p.display().to_string();
            let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@".contains(c);
            if p.chars().all(plain) {
                p
            } else {
                format!("'{}'", p.replace('\'', r"'\''"))
            }
        };
        path.is_dir().then(|| OldVm {
            path,
            remove: format!(
                "LIMA_HOME={0} limactl delete --force {NAME}; rm -rf {0} {1}",
                word(&lima),
                word(&home.join("bin/propel-linux-aarch64"))
            ),
        })
    }
}

/// What there is of Propel to uninstall ([`left`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Left {
    /// What `setup` installed, or as much of it as one that was cut short did.
    pub set_up: bool,
    /// Snapshots, images or volumes, which an uninstall without `--purge` leaves too.
    pub data: bool,
    /// Those, or anything else that only `--purge` removes: a cache, the API token.
    pub kept: bool,
}

pub fn left(ctx: &Ctx) -> Left {
    Left {
        set_up: AssetStore::new(&ctx.propel_home).has_any(),
        data: ctx.store().has_data(),
        kept: ctx.store().has_kept(),
    }
}

/// Refuses who the daemon in the run directory isn't for: root, whose files in the home its user couldn't
/// use or remove, and a home that isn't its own, whose servers would be mistaken for this one's.
pub fn for_us(ctx: &Ctx) -> Result<()> {
    if ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: "on a Mac Propel runs as you, not as root".into(),
            remedy: Some("the same command without sudo".into()),
        });
    }
    match ctx.store().run_dir_taken()? {
        None => Ok(()),
        Some(h) => Err(h.in_use(Some("another PROPEL_HOME: give each its own PROPEL_RUN_DIR"))),
    }
}

/// Refuses what could only go wrong later: what isn't [`for_us`], and a run directory whose sockets'
/// paths would be too long.
pub fn usable(ctx: &Ctx) -> Result<()> {
    for_us(ctx)?;
    #[cfg(unix)]
    propel_core::store::run_dir_fits(&ctx.run_dir)?;
    Ok(())
}

/// Whether the daemon that answered `h` is as the next one would be: of this build, and with the assets
/// that are installed, unless it is busy.
fn current(ctx: &Ctx, h: &Health) -> bool {
    h.build_id == BUILD && h.api == propel_proto::API_VERSION && (h.is_busy() || has_installed(ctx, h))
}

/// Whether the daemon that answered `h` started with the runtime assets that are installed now.
fn has_installed(ctx: &Ctx, h: &Health) -> bool {
    InstalledAssets::read_for(&AssetStore::new(&ctx.propel_home), BackendId::Hvf)
        .is_none_or(|i| i.assets_hash.to_string() == h.assets.assets_hash)
}

fn verdict(ctx: &Ctx, h: &Health, policy: Policy) -> Verdict {
    crate::handshake::verdict(h, current(ctx, h), true, policy)
}

/// The client for this Mac's daemon, once it is of this build ([module docs](self)). One that isn't
/// running is started by the first request.
pub fn connect(ctx: &Ctx, policy: Policy, say: &mut dyn FnMut(&str)) -> Result<Client> {
    usable(ctx)?;
    set_up(&ctx.store())?;
    let c = Client::new(ctx, None);
    let mut alone = None;
    // Asked to end, it had something to do.
    let mut stays = false;
    loop {
        let Some((h, asked)) = awake(ctx)? else {
            if !outdated_assets(ctx)? {
                return Ok(c);
            }
            if alone.is_some() {
                install(ctx, say)?;
                return Ok(c);
            }
            // Another command may start a daemon, or do this, while this one waits.
            alone = Some(replacing(ctx)?);
            continue;
        };
        match verdict(ctx, &h, policy) {
            Verdict::Current => return Ok(c),
            Verdict::Replace if !stays => {
                if alone.is_none() {
                    alone = Some(replacing(ctx)?);
                    continue;
                }
                say(&if h.build_id == BUILD {
                    "Replacing the propel daemon (its runtime assets were replaced)…".to_owned()
                } else {
                    format!("Replacing the propel daemon (build {} → {BUILD})…", h.build_id)
                });
                stays = stop(ctx, false)?.is_none();
            }
            Verdict::Drain => {
                say(&format!(
                    "warning: the daemon is build {} (this propel-engine is {BUILD}); it is replaced once it is idle",
                    h.build_id
                ));
                return Ok(c);
            }
            // It serves this build's commands well enough meanwhile.
            Verdict::Replace if h.build_id == BUILD => return Ok(c),
            Verdict::Replace | Verdict::Refuse => {
                let what = busy_of(&h, &asked).unwrap_or_else(|| IN_USE.to_owned());
                return Err(PropelError::VersionMismatch {
                    client: BUILD.to_owned(),
                    daemon: h.build_id,
                    remedy: Some(format!(
                        "it is busy ({what}): let that finish, or `propel-engine kill --all`"
                    )),
                });
            }
        }
    }
}

/// What a daemon does that doesn't end though its health names nothing.
const IN_USE: &str = "it answers another command";

/// Whether the runtime assets are of another build than this one, which can install its own.
fn outdated_assets(ctx: &Ctx) -> Result<bool> {
    // A dev build without the guest's side has none.
    Ok((ctx.payload)().is_ok() && assets(ctx)?.outdated())
}

fn assets(ctx: &Ctx) -> Result<Assets> {
    Assets::plan(ctx, None, Arch::Aarch64, BackendId::Hvf)
}

/// Installs this build's runtime assets, as `setup` does. No daemon may run.
fn install(ctx: &Ctx, say: &mut dyn FnMut(&str)) -> Result<()> {
    struct Said<'a>(std::cell::RefCell<&'a mut dyn FnMut(&str)>);
    impl propel_core::assets::Progress for Said<'_> {
        fn step(&self, msg: &str) {
            (self.0.borrow_mut())(msg);
        }
    }
    let a = assets(ctx)?;
    say(&format!("Installing runtime assets for build {BUILD}…"));
    a.ensure(ctx, false, &Said(std::cell::RefCell::new(say)), || {})
        .map(drop)
}

/// Brings a running daemon up to `setup`'s, which has just installed what there was to: ended if it isn't
/// of this build or with those assets, and unused; the next command starts one with them. What `setup` says
/// of it.
pub fn refresh(ctx: &Ctx) -> Result<String> {
    let _alone = replacing(ctx)?;
    let Some((h, c)) = awake(ctx)? else {
        return Ok("starts with the next command".to_owned());
    };
    if h.build_id == BUILD && h.api == propel_proto::API_VERSION && has_installed(ctx, &h) {
        return Ok("running".to_owned());
    }
    let busy = busy_of(&h, &c);
    if busy.is_none() && stop(ctx, false)?.is_some() {
        return Ok("replaced: starts with the next command".to_owned());
    }
    Ok(format!(
        "busy ({}), so it stays as it is until it is idle",
        busy.unwrap_or_else(|| IN_USE.to_owned())
    ))
}

/// `doctor`'s report on a Mac.
pub fn doctor(ctx: &Ctx, m: &propel_core::macos::MacFacts) -> DoctorReport {
    let home = std::iter::successors(Some(ctx.propel_home.as_path()), |p| p.parent()).find(|p| p.exists());
    let record = InstalledAssets::read_for(&AssetStore::new(&ctx.propel_home), BackendId::Hvf);
    let mut r = propel_core::doctor::macos_report(
        m,
        propel_core::macos::hypervisor(),
        propel_core::tool::Source::find().as_ref(),
        record.and_then(|i| i.e2fsprogs).as_ref(),
        home.and_then(propel_core::snapshots::hot::fs_space),
        crate::host::assets_status(ctx, Arch::Aarch64, BackendId::Hvf),
    );
    if let Some(old) = OldVm::find(&ctx.propel_home) {
        let what = format!(
            "not used any more, but its snapshots and volumes are still in it; to remove it: {}",
            old.remove
        );
        r.extend(vec![Check::new("old_vm", "Earlier Lima VM", Status::Warn, what)]);
    }
    let row = |status, summary: String| Check::new("daemon", "Daemon", status, summary);
    if let Err(e) = usable(ctx) {
        let fix = match &e {
            PropelError::EnvUnsupported { remedy: Some(r), .. } => r.clone(),
            _ => String::new(),
        };
        let what = Check::new("usable", "Its place", Status::Fail, e.to_string());
        r.extend(vec![what.fix(fix)]);
        return r;
    }
    let again = "propel-engine uninstall --force && propel-engine setup";
    r.extend(vec![match awake(ctx) {
        Ok(None) if installed(&ctx.propel_home) => {
            match ctx.store().holder().ok().flatten().and_then(|h| h.pid()) {
                Some(pid) => row(
                    Status::Warn,
                    format!("starting, or ending and saving its worlds (pid {pid}); commands wait for it"),
                )
                .fix(format!("if it stays so: {again}")),
                None => row(Status::Pass, "not running: the next command starts it".to_owned()),
            }
        }
        Ok(None) => row(Status::Skip, "needs the runtime assets".to_owned()),
        Ok(Some((h, _))) if current(ctx, &h) => row(
            Status::Pass,
            format!("build {}, {} instance(s)", h.build_id, h.instances),
        ),
        Ok(Some((h, _))) => row(
            Status::Warn,
            format!(
                "build {}, not this propel-engine's {BUILD} (replaced by the next command once idle)",
                h.build_id
            ),
        ),
        Err(e) => row(Status::Fail, format!("not answering: {e}")).fix(again),
    }]);
    r
}

/// Where the daemon listens.
#[cfg(unix)]
fn socket(ctx: &Ctx) -> PathBuf {
    ctx.run_dir.join(SOCKET_FILE)
}

/// The daemon, if it runs, whatever its build and API.
pub fn awake(ctx: &Ctx) -> Result<Option<(Health, Client)>> {
    // Where no socket can be, none listens.
    #[cfg(unix)]
    if std::os::unix::net::SocketAddr::from_pathname(socket(ctx)).is_err() {
        return Ok(None);
    }
    let c = Client::new(ctx, None).without_autostart();
    let t = Instant::now();
    let mut patience = SUCCESSOR;
    loop {
        let asked = Instant::now();
        match c.clone().with_timeout(patience).get("/v1/health") {
            Ok(h) => return Ok(Some((h, c))),
            // None runs, or one was just ending, ...
            Err(_) if !c.listening()? => return Ok(None),
            // ... and this is the one after it, ...
            Err(_) if t.elapsed() < SUCCESSOR => std::thread::sleep(Duration::from_millis(5)),
            // ... or the same, which now gets the time a busy one may take.
            Err(_) if patience == SUCCESSOR && asked.elapsed() >= SUCCESSOR => {
                patience = crate::connect::PROBE_TIMEOUT;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Held while the daemon is looked at to be replaced, so that no other command starts or ends one
/// meanwhile.
fn replacing(ctx: &Ctx) -> Result<FileLock> {
    let store = ctx.store();
    crate::client::start_lock(&store, || set_up(&store))
}

/// Ends the daemon, if one runs, and waits until it is gone, its worlds saved. That is a daemon's own
/// decision: one that is in use goes on (`None`). With `force` it ends all the same (`SIGTERM`, as a
/// terminal's Ctrl-C would), and is killed, its VMs with it, if it hasn't after [`STOP_WAIT`].
///
/// It is gone once its locks are free, which it holds until all is saved, long after it listens no
/// more. They are what this returns: while they are held, no other daemon runs.
fn stop(ctx: &Ctx, force: bool) -> Result<Option<DaemonLock>> {
    stop_within(ctx, force, STOP_WAIT)
}

#[cfg(target_os = "macos")]
fn stop_within(ctx: &Ctx, force: bool, mut patience: Duration) -> Result<Option<DaemonLock>> {
    let (store, sock) = (ctx.store(), socket(ctx));
    // Whether it was told: one that has ended meanwhile isn't there to be, another user's can't be.
    let signal = |pid: i32, s| {
        // SAFETY: a signal to a process that listens on the daemon's socket, or has its locks.
        if unsafe { libc::kill(pid, s) } == 0 {
            return Ok(true);
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
            return Err(PropelError::EnvUnsupported {
                message: format!("the daemon (pid {pid}) is another user's"),
                remedy: Some(format!("sudo kill {pid}")),
            });
        }
        Ok(false)
    };
    let (t, mut told, mut killed) = (Instant::now(), None, false);
    loop {
        let holder = match store.try_claim()? {
            Ok(lock) => return Ok(Some(lock)),
            Err(h) => h,
        };
        if holder.serves_elsewhere(&sock) {
            return Err(holder.in_use(Some("is to be ended first")));
        }
        // One that doesn't listen yet, or no more, or not for a moment. Only force ends it as it is: asked
        // before it listens, it couldn't decide.
        let by_lock = || holder.pid().filter(|_| force).map(u32::cast_signed);
        match told {
            None => {
                let end = if force {
                    libc::SIGTERM
                } else {
                    propel_core::daemon::listen::END_IF_UNUSED
                };
                if let Some(pid) = listener(&sock).or_else(by_lock)
                    && signal(pid, end)?
                {
                    told = Some(Instant::now());
                }
            }
            Some(at) if !force && at.elapsed() >= DECIDES_WITHIN && listener(&sock).is_some() => {
                return Ok(None);
            }
            Some(_) => {}
        }
        if t.elapsed() >= patience {
            if force
                && !killed
                && let Some(pid) = listener(&sock).or_else(by_lock)
                && signal(pid, libc::SIGKILL)?
            {
                killed = true;
                patience += Duration::from_secs(5);
                continue;
            }
            let why = if told.is_some() {
                format!("is still there {} s after it was told to end", patience.as_secs())
            } else {
                "still saves its worlds".to_owned()
            };
            return Err(holder.in_use(Some(&why)));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Elsewhere no daemon is started this way.
#[cfg(not(target_os = "macos"))]
fn stop_within(ctx: &Ctx, _: bool, _: Duration) -> Result<Option<DaemonLock>> {
    ctx.store().claim(Duration::ZERO).map(Some)
}

/// The process that listens on the Unix socket at `path`, whether or not it still answers.
#[cfg(target_os = "macos")]
fn listener(path: &Path) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let c = std::os::unix::net::UnixStream::connect(path).ok()?;
    let mut pid: libc::pid_t = 0;
    let mut len = libc::socklen_t::try_from(size_of::<libc::pid_t>()).ok()?;
    // SAFETY: the kernel writes at most `len` bytes to `pid`.
    let r = unsafe {
        libc::getsockopt(
            c.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut len,
        )
    };
    (r == 0 && pid > 1).then_some(pid)
}

/// `propel-engine uninstall` on a Mac ([`crate::uninstall`]): the daemon is ended, then what it keeps
/// in its run directory and its runtime assets go, and with `purge` its data; nothing else in the same
/// directories does. `idle` refuses, once no command can start or end one any more.
/// What was removed, and what purged.
pub fn remove(
    ctx: &Ctx,
    force: bool,
    purge: bool,
    idle: &dyn Fn() -> Result<()>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    remove_within(ctx, STOP_WAIT, force, purge, idle)
}

fn remove_within(
    ctx: &Ctx,
    patience: Duration,
    force: bool,
    purge: bool,
    idle: &dyn Fn() -> Result<()>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    for_us(ctx)?;
    // The locks need it.
    let had_run = ctx.run_dir.is_dir();
    // What a setup that was cut short left goes, too.
    let starting = crate::client::start_lock(&ctx.store(), || Ok(()))?;
    idle()?;
    // Held until all of it is gone: a daemon that somebody starts by hand would write to it.
    let held = stop_within(ctx, force, patience)?.ok_or_else(|| PropelError::InUse {
        kind: "daemon".into(),
        id: ctx.propel_home.display().to_string(),
        dependents: vec![IN_USE.to_owned()],
    })?;
    let store = ctx.store();
    let purged = if purge {
        store.remove_data()?
    } else {
        store.remove_empty();
        Vec::new()
    };
    store.remove_run()?;
    // The record last: until then this Mac is set up, and a run after one that was cut short goes on.
    let assets = AssetStore::new(&ctx.propel_home);
    let mut removed = Vec::new();
    if assets.remove()? {
        removed.push(assets.runtime);
    }
    store.release_for_good(held);
    drop(starting);
    if had_run && !ctx.run_dir.exists() {
        removed.push(ctx.run_dir.clone());
    }
    Ok((removed, purged))
}

#[cfg(test)]
mod tests;
