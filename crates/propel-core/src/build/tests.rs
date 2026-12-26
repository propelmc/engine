use super::*;
use crate::assets::download::tests::{Fake, http, ok};
use crate::first::First;
use crate::manifest::{Arch, DiskTierState, HostKernel, Vmm};
use crate::mc::join::tests::{Script, fake_server};
use crate::mc::slp::SlpResult;
use crate::resolve::Endpoints;
use crate::resolve::tests::{
    FILL, LP, MODRINTH, PAPER, VANILLA, VANILLA_URL, fill_stable, lp_versions_url, modrinth_versions,
    stable_url,
};
use crate::snapshots::hot::PAGE;
use crate::vm::StagingDir;
use crate::vm::{BakeReport, CloneSpec, Exited, PausedVm, RunningVm, SnapshotFiles, VmHandle};
use propel_guest_init::testkit::{FakeVm, fake_vm, jvm, load_agent, renew_agent};
use propel_proto::ErrorCode;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const LP_URL: &str = "https://cdn.modrinth.com/data/Vebnzrzj/versions/b0mk8uS6/LuckPerms-Bukkit-5.5.71.jar";
const PAPER_URL: &str = "https://fill-data.papermc.io/v1/objects/2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364/paper-26.3-273.jar";
const LP_CREATED: &str = "[12:00:02 INFO]: [LP] base was successfully created.\n";

fn online() -> Arc<Fake> {
    Fake::with(vec![
        (stable_url(), vec![ok(fill_stable().as_bytes())]),
        (PAPER_URL.into(), vec![ok(&PAPER)]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
        (lp_versions_url(), vec![ok(modrinth_versions().as_bytes())]),
        (LP_URL.into(), vec![ok(LP)]),
    ])
}

/// What the fake hypervisor should do wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fail {
    None,
    Bake,
    /// The bake ran, but Paper exited non-zero.
    BakeExit,
    /// So it did, for lack of memory.
    BakeStarved,
    Boot,
    Pause,
    Snapshot,
    /// A base can't be restored.
    Restore,
    /// Nor a clone be made a snapshot of.
    PauseClone,
    /// A clone's memory can't be read any more: from the load of the plugins on, which it never answers, or
    /// just as it is made a snapshot of.
    MemoryAtLoad,
    MemoryAtPause,
}

#[derive(Debug, Default)]
struct Calls {
    bakes: Vec<PathBuf>,
    /// Bakes whose `during` ran against a serving fake VM.
    bake_hooks: u32,
    bake_egress: Vec<LaunchEgress>,
    /// Every boot's [`VmSpec::fast_boot`], the bakes' included, in order.
    fast_boots: Vec<bool>,
    /// What each bake waited for.
    bakes_ready: Vec<Ready>,
    boots: Vec<VmSpec>,
    clones: Vec<CloneSpec>,
    /// The files that each clone was to load.
    loads: Vec<Vec<String>>,
    kills: u32,
    snapshots: u32,
    /// The chunks the agent in the JVM was asked to hold, and `left` when the warmup player left.
    chunks_held: Vec<String>,
}

/// The line that a visit waits for.
const LEFT: &str = "PropelWarmup left the game";

/// Boots a [`FakeVm`] (the real guest control server over a fake vsock) and "snapshots" a fixed
/// memory image.
struct FakeHv {
    instances: tempfile::TempDir,
    mem: Vec<u8>,
    fail: Cell<Fail>,
    calls: Arc<Mutex<Calls>>,
    /// The game server each boot gets ([`fake_server`]): what it does on the warmup join.
    game: RefCell<Script>,
    /// What a clone's does, if it is something else.
    late_game: RefCell<Option<Script>>,
    /// What Paper logs once the warmup player is gone ([`LEFT`]).
    on_leaving: Cell<Option<&'static str>>,
    /// What the agent in its JVM says when it is asked to hold chunks.
    holds: Cell<&'static str>,
    /// Whether Paper saved the warmup player's files (the fake guest's server dir has them).
    saves_player: Cell<bool>,
    /// A directory (with a file in it) where the player's data file goes: `forget_player` fails.
    unremovable_player: Cell<bool>,
    /// A file in the fake server's directory that changes how it ticks (`fake_vm`): `no-ticks`, `stuck`,
    /// `silent`.
    ticks: Cell<Option<&'static str>>,
    /// The protocol the boot's readiness ping saw.
    protocol: Cell<i64>,
    /// Stands in for the gVisor backend: no prep, a `pages_meta.img` with the checkpoint.
    gvisor: Cell<bool>,
    /// A bake boots a serving fake VM for its `during` (a pre-join).
    bake_serves: Cell<bool>,
    /// The server never logs `Done (`.
    no_done: Cell<bool>,
    /// What every boot says of itself.
    note: Cell<Option<&'static str>>,
    /// What a clone's load agent answers: that it loaded every jar, without this. `unable` is any server's word.
    load_says: Cell<Option<&'static str>>,
    /// What a clone's server logs as it loads plugins.
    load_logs: Cell<Option<&'static str>>,
    /// The first plugin turns itself off in a server that starts without the second.
    needs: Cell<Option<(&'static str, &'static str)>>,
    /// A plugin that turns itself off in every server.
    off: Cell<Option<&'static str>>,
    /// One that does so after a while in a server that plugins were loaded into.
    off_late: Cell<Option<&'static str>>,
    /// A command that two plugins have.
    shares: Cell<Option<Shares>>,
    /// Of the times that a clone's load agent is asked how the plugins run: from which on plugin A has work running,
    /// and from which on no more.
    works: Cell<(usize, usize)>,
    /// The page that each clone's server asks for first.
    asks_first: Cell<Option<u64>>,
    /// Whether the JVMs take commands, and whether the next garbage collection needs long.
    collects: Cell<bool>,
    slow_gc: Arc<Mutex<bool>>,
    /// What the guest says on the console of a VM that boots, and of a clone.
    says: Cell<[&'static str; 2]>,
    /// How much of its memory a clone's server never asked for.
    never_asked_for: Cell<u64>,
    /// Whatever fails did because the kernel ended the VM for want of memory.
    out_of_memory: Cell<bool>,
    /// Who may end the VMs from outside.
    behind: RefCell<Option<Arc<crate::behind::Behind>>>,
}

impl crate::behind::Running for propel_guest_init::testkit::Connections {
    fn end(&self) {
        self.cut();
    }
    fn hurry(&self) {}
}

/// The plugins whose jars are among `files`, by the names that these tests give them.
fn plugin_names<'a>(files: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let jar = |f: &str| Some(f.strip_prefix("plugins/")?.strip_suffix(".jar")?.to_uppercase());
    files.into_iter().filter_map(jar).collect()
}

/// What the load agent says of plugins that run.
fn loaded(names: &[String]) -> String {
    names.iter().map(|n| format!("loaded\t{n}\t1.0\n")).collect()
}

/// Both of two plugins have the command `/x`.
#[derive(Debug, Clone, Copy)]
struct Shares {
    plugins: [&'static str; 2],
    /// Who gets it where all have started, and who where some came late, unless they don't share it there.
    start: Option<&'static str>,
    late: Option<&'static str>,
    /// It is only there a while after a late one has loaded.
    later: bool,
}

impl Shares {
    /// What the load agent says of it in a server with the plugins `names`.
    fn said(self, names: &[String], has: &str) -> String {
        let [a, b] = self.plugins;
        if [a, b].iter().all(|p| names.iter().any(|n| n == p)) {
            format!("shared\tx\t{has}\tdeclared {a}\tdeclared {b}\n")
        } else {
            String::new()
        }
    }
}

impl FakeHv {
    fn new() -> FakeHv {
        let mut mem = vec![0u8; (2 * PAGE) as usize];
        mem[..PAGE as usize].fill(0x5a);
        FakeHv {
            instances: tempfile::tempdir().unwrap(),
            mem,
            fail: Cell::new(Fail::None),
            calls: Arc::default(),
            game: RefCell::new(Script::default()),
            late_game: RefCell::default(),
            on_leaving: Cell::new(Some(LEFT)),
            holds: Cell::new("ok chunks=81 loaded=81"),
            saves_player: Cell::new(true),
            unremovable_player: Cell::new(false),
            ticks: Cell::new(None),
            protocol: Cell::new(777),
            gvisor: Cell::new(false),
            bake_serves: Cell::new(false),
            note: Cell::new(None),
            load_says: Cell::new(None),
            load_logs: Cell::new(None),
            needs: Cell::new(None),
            off: Cell::new(None),
            off_late: Cell::new(None),
            shares: Cell::new(None),
            works: Cell::new((0, 0)),
            asks_first: Cell::new(None),
            collects: Cell::new(false),
            no_done: Cell::new(false),
            slow_gc: Arc::default(),
            says: Cell::default(),
            never_asked_for: Cell::new(0),
            out_of_memory: Cell::new(false),
            behind: RefCell::new(None),
        }
    }
}

/// The files Paper saves for the warmup player, as the fake guest's server dir holds them (the
/// guest's `forget_player` reports each one it removed).
const WARMUP_FILES: [&str; 3] = [
    "world/players/data/eb5abcb6-ece6-3229-9839-f210e856f29f.dat",
    "world/players/stats/eb5abcb6-ece6-3229-9839-f210e856f29f.json",
    "world/players/advancements/eb5abcb6-ece6-3229-9839-f210e856f29f.json",
];

#[derive(Debug)]
struct FakeRunning {
    handle: VmHandle,
    _vm: FakeVm,
    mem: Vec<u8>,
    fail: Fail,
    calls: Arc<Mutex<Calls>>,
    gvisor: bool,
    lost: Arc<AtomicBool>,
    loses_at_pause: bool,
    asked_first: Option<u64>,
    never_loaded: u64,
}

/// The guest of the VM in `dir` says these `lines` on its console.
fn say(dir: &Path, lines: &str) {
    let log = dir.join(crate::fc::config::SERIAL_LOG);
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    for l in lines.lines() {
        write!(log, "propel-guest-init: {l}\r\n").unwrap();
    }
}

impl Drop for FakeRunning {
    fn drop(&mut self) {
        self.calls.lock().unwrap().kills += 1;
        // Ends its game server, which gets no player any more.
        drop(std::net::TcpStream::connect(self.handle.direct));
    }
}

impl RunningVm for FakeRunning {
    fn handle(&self) -> &VmHandle {
        &self.handle
    }
    fn pause(self: Box<Self>) -> Result<Box<dyn PausedVm>> {
        if self.fail == Fail::Pause {
            // Like Firecracker's: the VM is killed (dropped) on the way out.
            return Err(PropelError::BootFailed {
                message: "pause: 400 boom".into(),
                log_tail: vec![],
            });
        }
        if self.loses_at_pause {
            self.lost.store(true, Ordering::SeqCst);
            return Err(self.memory_failure().unwrap());
        }
        Ok(Box::new(FakePaused(*self)))
    }
    fn kill(self: Box<Self>) -> Result<Exited> {
        Ok(Exited {
            code: None,
            signal: Some(9),
        })
    }
    fn lost(&self) -> Arc<AtomicBool> {
        self.lost.clone()
    }
    fn memory_failure(&self) -> Option<PropelError> {
        let is_lost = self.lost.load(Ordering::SeqCst);
        is_lost.then(|| crate::vmm::guest_crashed("the UFFD handler failed: chunk 7".into(), vec![]))
    }
    fn first(&self) -> Option<First> {
        let page = self.asked_first?;
        Some(First::unknown(crate::uffd::HUGE).next(vec![page]))
    }
}

#[derive(Debug)]
struct FakePaused(FakeRunning);

impl PausedVm for FakePaused {
    fn handle(&self) -> &VmHandle {
        &self.0.handle
    }
    fn pause_ms(&self) -> f64 {
        0.5
    }
    fn snapshot_and_kill(
        self: Box<Self>,
        dst: &StagingDir,
        dumped: &mut dyn FnMut(),
    ) -> Result<(SnapshotFiles, Exited)> {
        let vm = self.0;
        vm.calls.lock().unwrap().snapshots += 1;
        if vm.fail == Fail::Snapshot {
            return Err(PropelError::Internal("snapshot/create: 400 boom".into()));
        }
        std::fs::write(dst.vmstate(), b"vmstate-bytes").unwrap();
        std::fs::write(dst.mem(), &vm.mem).unwrap();
        let pages_meta = vm.gvisor.then(|| {
            let p = dst.path().join(crate::gvisor::PAGES_META_IMG);
            std::fs::write(&p, b"pages-meta").unwrap();
            p
        });
        dumped();
        Ok((
            SnapshotFiles {
                vmstate: dst.vmstate(),
                mem: dst.mem(),
                pages_meta,
                create_ms: 12.0,
                never_loaded: vm.never_loaded,
            },
            Exited {
                code: None,
                signal: Some(9),
            },
        ))
    }
    fn kill(self: Box<Self>) -> Result<Exited> {
        Ok(Exited {
            code: None,
            signal: Some(9),
        })
    }
}

impl Hypervisor for FakeHv {
    fn backend(&self) -> propel_proto::api::BackendId {
        if self.gvisor.get() {
            propel_proto::api::BackendId::Gvisor
        } else {
            propel_proto::api::BackendId::Firecracker
        }
    }

    fn out_of_memory(&self) -> bool {
        self.out_of_memory.get()
    }

    fn boot(&self, spec: &VmSpec, note: &mut dyn FnMut(String)) -> Result<Box<dyn RunningVm>> {
        self.note.get().into_iter().for_each(|n| note(n.into()));
        self.calls.lock().unwrap().boots.push(spec.clone());
        self.calls.lock().unwrap().fast_boots.push(spec.fast_boot);
        if self.fail.get() == Fail::Boot {
            let d = tempfile::tempdir().unwrap();
            say(d.path(), self.says.get()[0]);
            return Err(boot::boot_failure("not ready in time".into(), d.path(), &[]));
        }
        let vm = self.start(spec);
        say(&vm.handle.dir, self.says.get()[0]);
        let names = self.started_with(&spec.server_image);
        let unable = self.load_says.get().filter(|s| s.starts_with("unable"));
        let shared = self
            .shares
            .get()
            .and_then(|s| Some(s.said(&names, s.start?)))
            .unwrap_or_default();
        load_agent(&vm._vm.guest.paths.load_socket, move |dir| {
            assert!(
                !dir.join("plugins").exists(),
                "it is only asked which plugins run"
            );
            unable.map_or_else(|| loaded(&names) + &shared + "ok\n", str::to_owned)
        });
        Ok(Box::new(vm))
    }

    fn restore(&self, spec: &CloneSpec) -> Result<Box<dyn RunningVm>> {
        self.calls.lock().unwrap().clones.push(spec.clone());
        if self.fail.get() == Fail::Restore {
            return Err(PropelError::restore_failed("snapshot/load: 400 boom"));
        }
        let late = self.late_game.borrow().clone();
        let usual = late.map(|g| self.game.replace(g));
        let mut vm = self.start_as(&spec.id, &spec.started, true);
        usual.map(|g| self.game.replace(g));
        say(&vm.handle.dir, self.says.get()[1]);
        vm.asked_first = self.asks_first.get();
        vm.never_loaded = self.never_asked_for.get();
        match self.fail.get() {
            Fail::PauseClone => vm.fail = Fail::Pause,
            Fail::MemoryAtPause => vm.loses_at_pause = true,
            _ => {}
        }
        let lost = (self.fail.get() == Fail::MemoryAtLoad).then(|| vm.lost.clone());
        let (calls, says, logs) = (self.calls.clone(), self.load_says.get(), self.load_logs.get());
        let guest = vm._vm.guest.clone();
        // The rootfs is the first drive.
        let running = Mutex::new(self.started_with(&spec.drives[1].path));
        let off = [self.off.get(), self.off_late.get()].map(Option::unwrap_or_default);
        let shares = self.shares.get();
        let (works, asked) = (self.works.get(), AtomicUsize::new(0));
        let shared = move |names: &[String]| {
            shares
                .and_then(|s| Some(s.said(names, s.late?)))
                .unwrap_or_default()
        };
        load_agent(&vm._vm.guest.paths.load_socket, move |dir| {
            let mut running = running.lock().unwrap();
            if !dir.join("plugins").exists() {
                let is_busy = (works.0..works.1).contains(&asked.fetch_add(1, Ordering::SeqCst));
                let busy = if is_busy { "busy\tA\nbusy\tB\n" } else { "" };
                return loaded(&running) + &shared(&running) + busy + "ok\n";
            }
            if let Some(lost) = &lost {
                lost.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_secs(20));
                return String::new();
            }
            let files: Vec<String> = tree(dir).into_keys().collect();
            if let Some(line) = logs {
                guest.java.console(line).unwrap();
                propel_guest_init::testkit::wait_for_line(&guest.logs, line);
            }
            let names = plugin_names(files.iter().map(String::as_str));
            let mut all = loaded(&names);
            running.extend(names);
            if shares.is_some_and(|s| !s.later) {
                all += &shared(&running);
            }
            running.retain(|n| !off.contains(&&**n));
            calls.lock().unwrap().loads.push(files);
            match says {
                // The plugins run all the same.
                Some(but) if but.starts_with("unlike") || but.starts_with("off") => all + but + "ok\n",
                Some(not) => not.to_owned(),
                None => all + "problem\t[A] no database\nok\n",
            }
        });
        Ok(Box::new(vm))
    }

    fn bake(
        &self,
        spec: &VmSpec,
        note: &mut dyn FnMut(String),
        during: &mut dyn FnMut(&VmHandle) -> Result<()>,
    ) -> Result<BakeReport> {
        self.note.get().into_iter().for_each(|n| note(n.into()));
        self.calls.lock().unwrap().bake_egress.push(spec.egress);
        self.calls.lock().unwrap().fast_boots.push(spec.fast_boot);
        assert!(spec.id.starts_with("bake-"), "{}", spec.id);
        self.calls.lock().unwrap().bakes.push(spec.server_image.clone());
        self.calls.lock().unwrap().bakes_ready.push(spec.ready.clone());
        if self.fail.get() == Fail::Bake {
            return Err(PropelError::BootFailed {
                message: "the server exited with 1 before it was ready".into(),
                log_tail: vec![],
            });
        }
        if self.bake_serves.get() {
            // A bake whose server answers the pre-join (the build's `during`).
            let vm = self.start(spec);
            let done = during(&vm.handle);
            // Like Firecracker's: the bake's instance dir goes with it.
            let _ = std::fs::remove_dir_all(&vm.handle.dir);
            done?;
            self.calls.lock().unwrap().bake_hooks += 1;
        } else {
            spec.started.tell(1);
            during(&VmHandle {
                id: spec.id.clone(),
                dir: self.instances.path().join(&spec.id),
                pid: 1,
                slot: 0,
                direct: "127.0.0.1:9".parse().unwrap(),
                log_offset: 0,
                boot_ms: 1.0,
                paper_done_secs: None,
                slp: None,
            })?;
        }
        // Paperclip's output lands on the (rw) drive.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&spec.server_image)
            .unwrap();
        f.write_all(b"\nversions/26.3/paper-26.3.jar\n").unwrap();
        Ok(BakeReport {
            boot_ms: 9000.0,
            paper_done_secs: (!self.no_done.get()).then_some(8.0),
            paper_exit_code: match self.fail.get() {
                Fail::BakeExit => 1,
                Fail::BakeStarved => 137,
                _ => 0,
            },
            log_tail: match self.fail.get() {
                Fail::BakeStarved => {
                    vec!["propel-guest-init: the server ran out of memory: it has 1024 MiB".into()]
                }
                _ => vec!["propel-guest-init: powering off".into()],
            },
            server_log: vec!["\u{1b}[31m[ERROR] plugin crashed".into()],
        })
    }
}

impl FakeHv {
    /// The plugins that run once the server in `image` has started.
    fn started_with(&self, image: &Path) -> Vec<String> {
        let image = std::fs::read_to_string(image).unwrap_or_default();
        let all = plugin_names(image.lines());
        let lacks = |name: &str| !all.iter().any(|n| n == name);
        let is_off = |n: &str| {
            let needs = self.needs.get().filter(|(one, _)| *one == n);
            self.off.get() == Some(n) || needs.is_some_and(|(_, other)| lacks(other))
        };
        all.iter().filter(|n| !is_off(n)).cloned().collect()
    }

    /// A running fake VM for `spec`: the guest's control server over a fake vsock, a fake game
    /// server on its direct address.
    fn start(&self, spec: &VmSpec) -> FakeRunning {
        self.start_as(&spec.id, &spec.started, matches!(spec.ready, Ready::Slp))
    }

    fn start_as(&self, id: &str, started: &Started, pings: bool) -> FakeRunning {
        started.tell(1);
        warmup_join::tests::server_starts(self.on_leaving.get(), self.ticks.get());
        let vm = fake_vm(0, 0, true, LP_CREATED);
        if let Some(f) = self.ticks.get() {
            std::fs::write(vm.dir.path().join(f), b"").unwrap();
        }
        let server_dir = vm.dir.path().join("server");
        std::fs::create_dir_all(&server_dir).unwrap();
        if self.collects.get() {
            let slow = self.slow_gc.clone();
            jvm(vm.dir.path(), vm.guest.java.pid().unwrap(), move |_| {
                let is_slow = std::mem::take(&mut *slow.lock().unwrap());
                std::thread::sleep(Duration::from_secs(if is_slow { 20 } else { 0 }));
                "0\nCommand executed successfully\n".into()
            });
        }
        if let Some(b) = &*self.behind.borrow() {
            b.runs(Arc::new(vm.connections.clone()));
        }
        if self.unremovable_player.get() {
            std::fs::create_dir_all(server_dir.join(WARMUP_FILES[0]).join("in-the-way")).unwrap();
        }
        // Paper's game port: a fake server that, once the warmup player left, has saved it and logs
        // that (through the fake console, which echoes the line).
        let guest = vm.guest.clone();
        let on_leaving = self.on_leaving.get();
        let saves = self.saves_player.get();
        let (holds, calls) = (self.holds.get(), self.calls.clone());
        renew_agent(&vm.guest.paths.renew_socket, move |request| {
            if request == "renew" {
                return "ok generators=1 threads=1 server=none\n".into();
            }
            calls.lock().unwrap().chunks_held.push(request.to_owned());
            format!("{holds}\n")
        });
        let calls = self.calls.clone();
        let (game, _) = fake_server(self.game.borrow().clone(), move || {
            calls.lock().unwrap().chunks_held.push("left".to_owned());
            for p in WARMUP_FILES.iter().filter(|_| saves).map(|f| server_dir.join(f)) {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                if !p.is_dir() {
                    std::fs::write(p, b"saved").unwrap();
                }
            }
            if let Some(line) = on_leaving.map(str::to_owned) {
                let req = propel_proto::control::Request {
                    id: 1,
                    op: propel_proto::control::Op::Console { line },
                };
                guest.answer(&req);
            }
        });
        // Like Firecracker's: an instance dir that outlives the VM, holding the vsock and logs.
        let dir = self.instances.path().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&vm.uds, dir.join(propel_proto::guest::VSOCK_UDS)).unwrap();
        std::fs::write(dir.join(crate::fc::config::SERIAL_LOG), "[    0.1] serial line\n").unwrap();
        let handle = VmHandle {
            id: id.to_owned(),
            dir,
            pid: 1,
            slot: 3,
            direct: game,
            log_offset: vm.guest.logs.end(),
            boot_ms: 1500.0,
            paper_done_secs: (!self.no_done.get()).then_some(1.0),
            // A log readiness never pinged: the warmup join pings for the protocol itself.
            slp: pings.then(|| SlpResult {
                address: game.to_string(),
                version: "Paper 26.3".into(),
                protocol: self.protocol.get(),
                players: None,
                motd: "A Minecraft Server".into(),
                latency_ms: 0.2,
                total_ms: 1.0,
            }),
        };
        FakeRunning {
            handle,
            _vm: vm,
            mem: self.mem.clone(),
            fail: self.fail.get(),
            calls: self.calls.clone(),
            gvisor: self.gvisor.get(),
            lost: Arc::default(),
            loses_at_pause: false,
            asked_first: None,
            never_loaded: 0,
        }
    }
}

/// "Packs" a dir into a listing of its files and contents.
#[derive(Default)]
struct FakeImages {
    packed: RefCell<Vec<BTreeMap<String, String>>>,
    /// What `extract` copies out: a tree standing in for the baked image's.
    baked: RefCell<Option<PathBuf>>,
    extracts: RefCell<Vec<String>>,
    fscks: Cell<u32>,
    /// `fsck` reports uncorrectable errors (exit 4); `shrink` fails.
    broken: Cell<Option<&'static str>>,
}

fn tree(dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
                out.insert(
                    rel,
                    String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned(),
                );
            }
        }
    }
    out
}

impl ImageOps for FakeImages {
    fn pack(&self, dir: &Path, img: &Path, size_mib: u64) -> Result<()> {
        assert!(size_mib >= boot::BAKE_HEADROOM_MIB);
        let t = tree(dir);
        let listing: Vec<String> = t.keys().cloned().collect();
        std::fs::write(img, listing.join("\n")).unwrap();
        self.packed.borrow_mut().push(t);
        Ok(())
    }
    fn fsck(&self, _: &Path) -> Result<i32> {
        self.fscks.set(self.fscks.get() + 1);
        if self.broken.get() == Some("fsck") {
            return Err(PropelError::Internal("e2fsck exited 4".into()));
        }
        Ok(0)
    }
    fn shrink(&self, img: &Path, slack_mib: u64) -> Result<u64> {
        assert_eq!(slack_mib, IMAGE_SLACK_MIB);
        if self.broken.get() == Some("shrink") {
            return Err(PropelError::Internal("resize2fs exited 1".into()));
        }
        Ok(std::fs::metadata(img).unwrap().len())
    }
    fn extract(&self, _: &Path, dir: &str, out: &Path) -> Result<()> {
        self.extracts.borrow_mut().push(dir.to_owned());
        if let Some(src) = self.baked.borrow().as_ref()
            && src.join(dir).is_dir()
        {
            copy_tree(&src.join(dir), &out.join(dir));
        }
        Ok(())
    }
}

fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &dst.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), dst.join(e.file_name())).unwrap();
        }
    }
}

/// Models the real tier: the first mount hides what was written under shm before it, and an
/// unmounted tier refuses files.
struct Pool {
    shm: PathBuf,
    mounts: Cell<u32>,
    created: RefCell<Vec<u64>>,
    /// The room each hot file took over (MiB), its VM's.
    taken_over: RefCell<Vec<Option<u64>>>,
    /// How many more hot files are refused for room.
    refuse_hot: Cell<u32>,
    /// The host has the memory, but can make no 2 MiB pages of it.
    in_pieces: Cell<bool>,
    /// What each room was told fills it, as it was told.
    fills: Arc<Mutex<Vec<Option<crate::instance::Reservation>>>>,
    released: RefCell<Vec<HotKind>>,
    /// RAM held for each boot ([`HotEnv::room`]), by its parts, and how many holds are still alive.
    rooms: RefCell<Vec<Vec<u64>>>,
    held: Arc<std::sync::atomic::AtomicU32>,
    refuse_room: Cell<bool>,
    /// The calls of [`HotEnv::room`] (counted from 0) refused besides, each followed by a
    /// release of `frees` (room freed elsewhere while that call was being refused).
    refuse_calls: RefCell<Vec<usize>>,
    frees: RefCell<Option<Arc<crate::daemon::gate::Gate>>>,
    /// Each staging file's size, and the holds alive once it was there ([`HotEnv::stage_ahead`]).
    staged: RefCell<Vec<(u64, u32)>>,
    /// Whether each of them was to become a hot file.
    becomes_hot: RefCell<Vec<bool>>,
    /// What [`HotEnv::stage`] says: allocated or not, or no room on its tmpfs (`None`).
    allocates: Cell<Option<bool>>,
}

/// A [`Pool::room`] hold: counted while alive.
struct Held(Arc<std::sync::atomic::AtomicU32>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Pool {
    fn new(shm: PathBuf) -> Self {
        Pool {
            shm,
            mounts: Cell::new(0),
            created: RefCell::default(),
            taken_over: RefCell::default(),
            refuse_hot: Cell::new(0),
            in_pieces: Cell::new(false),
            fills: Arc::default(),
            released: RefCell::default(),
            rooms: RefCell::default(),
            held: Arc::default(),
            refuse_room: Cell::new(false),
            refuse_calls: RefCell::default(),
            frees: RefCell::default(),
            staged: RefCell::default(),
            becomes_hot: RefCell::default(),
            allocates: Cell::new(Some(true)),
        }
    }

    fn mounted(&self) -> Result<()> {
        if self.mounts.get() == 0 {
            return Err(PropelError::internal("the hot tier is not mounted"));
        }
        Ok(())
    }
}

impl HotEnv for Pool {
    fn mount(&self, _: &HotKind) -> Result<()> {
        if self.mounts.get() == 0 && self.shm.exists() {
            std::fs::remove_dir_all(&self.shm).unwrap();
        }
        self.mounts.set(self.mounts.get() + 1);
        Ok(())
    }
    fn check(&self, _: &HotKind) -> Result<()> {
        self.mounted()
    }
    fn create(
        &self,
        kind: &HotKind,
        path: &Path,
        bytes: u64,
        over: &mut Option<snapshots::hot::Hold>,
    ) -> Result<snapshots::hot::HotFile> {
        self.mounted()?;
        if self.in_pieces.get() && *kind == HotKind::Hugetlbfs {
            return Err(no_room(
                "memory (the host could make only 40 of 576 2 MiB pages)",
                512,
            ));
        }
        if let Some(n) = self.refuse_hot.get().checked_sub(1) {
            self.refuse_hot.set(n);
            return Err(no_room("2 MiB hugepages", 512));
        }
        self.taken_over
            .borrow_mut()
            .push(over.as_ref().map(|h| h.ram() >> 20));
        self.created.borrow_mut().push(bytes);
        snapshots::hot::HotFile::create(kind, path, bytes)
    }
    fn release(&self, kind: &HotKind, _: u64) {
        self.released.borrow_mut().push(kind.clone());
    }
    fn stage(&self, _: &crate::vm::StagingDir, _: u64) -> Result<bool> {
        self.allocates
            .get()
            .ok_or_else(|| no_room("the staging tmpfs", 0))
    }
    fn stage_ahead(
        &self,
        to: &crate::vm::StagingDir,
        bytes: u64,
        room: Option<snapshots::hot::Hold>,
        becomes_hot: bool,
    ) -> snapshots::hot::Staging {
        let s = snapshots::hot::Staging::over(self.stage(to, bytes), room);
        let held = self.held.load(std::sync::atomic::Ordering::SeqCst);
        self.staged.borrow_mut().push((bytes >> 20, held));
        self.becomes_hot.borrow_mut().push(becomes_hot);
        s
    }
    fn room(&self, parts: &[u64], what: crate::instance::RamUse) -> Result<Vec<snapshots::hot::Hold>> {
        assert_eq!(what, crate::instance::RamUse::Build);
        self.rooms
            .borrow_mut()
            .push(parts.iter().map(|b| b >> 20).collect());
        let call = self.rooms.borrow().len() - 1;
        let refused = self.refuse_calls.borrow().contains(&call);
        if refused && let Some(g) = &*self.frees.borrow() {
            g.released();
        }
        if self.refuse_room.get() || refused {
            return Err(no_room(what.resource(), parts.iter().sum::<u64>() >> 20));
        }
        let hold = |&ram: &u64| {
            self.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fills = self.fills.clone();
            let filler = snapshots::hot::Filler::new(move |vm| fills.lock().unwrap().push(vm));
            snapshots::hot::Hold::new(ram, Held(self.held.clone())).filled_by(filler)
        };
        Ok(parts.iter().map(hold).collect())
    }
}

fn no_room(resource: &str, need: u64) -> PropelError {
    PropelError::CapacityExhausted {
        unit: "MiB".into(),
        resource: resource.into(),
        need,
        available: 0,
        retry_after_s: 1,
    }
}

struct Fx {
    _d: tempfile::TempDir,
    dir: PathBuf,
    store: Store,
    rootfs: InstalledFile,
    host: HostFacts,
    hv: FakeHv,
    images: FakeImages,
    pool: Pool,
    hot_kind: HotKind,
    backing: crate::backing::BackingDecision,
    /// Builds defer the disk tier (the daemon's builder).
    defer: std::cell::Cell<bool>,
    /// The commit's staging goes once the hot tier was filled: the commit fails.
    break_commit: std::cell::Cell<bool>,
    /// Every progress message as it happens, for a thread watching a build in flight.
    seen: Arc<Mutex<Vec<String>>>,
    /// The daemon's admission through its capacity gate (none: refused at once).
    admission: std::cell::RefCell<Option<crate::daemon::gate::BuildAdmission>>,
    clones: Cell<Option<layered::CloneFrom>>,
    bases: Option<Box<dyn layered::Bases>>,
}

const RECIPE: &str = r#"plugins = ["./plugins", "modrinth:luckperms@5.5.71"]
[server]
type = "paper@26.3"
eula = true
[snapshot]
warmup = [ { line = "lp creategroup base", expect = "successfully created", timeout = "5s" } ]
settle = "10ms"
prep = false
"#;

impl Fx {
    fn new() -> Fx {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("proj");
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::write(dir.join("plugins/a.jar"), b"a").unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        let pool = Pool::new(store.shm());
        // Where the store keeps the rootfs of the host's `assets_hash` (below).
        let rootfs_path = crate::assets::AssetStore::new(&store.home).rootfs(&Digest([0xa5; 32]));
        std::fs::create_dir_all(rootfs_path.parent().unwrap()).unwrap();
        std::fs::write(&rootfs_path, b"rootfs").unwrap();
        let rootfs = InstalledFile::record(&rootfs_path).unwrap();
        let host = HostFacts {
            vmm: Vmm {
                name: "firecracker".into(),
                version: "1.18.0".into(),
                sha256: Sha256Hex([0xfc; 32]),
                extra: Map::new(),
            },
            host_kernel: HostKernel {
                release: "7.0.0".into(),
                version: "#1 SMP".into(),
                extra: Map::new(),
            },
            cpu_fingerprint: Digest([0xc9; 32]),
            arch: Arch::X86_64,
            assets_hash: Digest([0xa5; 32]),
        };
        Fx {
            _d: d,
            dir,
            store,
            rootfs,
            host,
            hv: FakeHv::new(),
            images: FakeImages::default(),
            pool,
            hot_kind: HotKind::Tmpfs,
            backing: crate::backing::BackingDecision::only(propel_proto::api::MemoryBacking::File4k, ""),
            defer: std::cell::Cell::new(false),
            break_commit: std::cell::Cell::new(false),
            seen: Arc::default(),
            admission: std::cell::RefCell::default(),
            clones: Cell::new(None),
            bases: None,
        }
    }

    fn recipe(&self, text: &str) -> Recipe {
        Recipe::from_toml(text, Some("proj/propel.toml")).unwrap()
    }

    /// The builder under test, over this fixture, `h` and the daemon's `admission` if set.
    fn builder<'a>(
        &'a self,
        h: &'a crate::assets::download::Http,
        admission: Option<&'a crate::daemon::gate::BuildAdmission>,
    ) -> Builder<'a> {
        Builder {
            store: &self.store,
            resolver: Resolver {
                http: h,
                store: &self.store,
                endpoints: Endpoints {
                    fill: FILL.into(),
                    modrinth: MODRINTH.into(),
                    ..Endpoints::default()
                },
                backend: propel_proto::api::BackendId::Firecracker,
            },
            hv: &self.hv,
            images: &self.images,
            rootfs: &self.rootfs,
            host: &self.host,
            hot_kind: self.hot_kind.clone(),
            backing: &self.backing,
            hot_env: &self.pool,
            admission: admission.map(|a| a as &dyn Admission),
            defer_disk_tier: self.defer.get(),
            compress: &snapshots::compress_now,
            clones: self.clones.get(),
            bases: self.bases.as_deref(),
        }
    }

    fn build_with(
        &self,
        t: Arc<Fake>,
        recipe: &Recipe,
        lock: Option<&Lock>,
        opts: &BuildOptions,
    ) -> (Result<Built>, Vec<(BuildPhase, String)>) {
        let h = http(t);
        let admission = self.admission.borrow();
        let b = self.builder(&h, admission.as_ref());
        let mut events = Vec::new();
        let input = BuildInput {
            recipe,
            dir: &self.dir,
            origin: Some("proj/propel.toml"),
            lock,
            inputs: None,
        };
        let mut progress = |p, m: String| {
            if p == BuildPhase::Commit && self.break_commit.get() {
                std::fs::remove_dir_all(self.store.snapshots_dir().join(store::STAGING)).unwrap();
            }
            self.seen.lock().unwrap().push(m.clone());
            events.push((p, m));
        };
        let r = b.build(input, opts, &mut progress);
        (r, events)
    }

    /// `Builder::rebuild` of `stale` (offline: no HTTP answers).
    fn rebuild(&self, stale: &Manifest) -> (Result<Built>, Vec<(BuildPhase, String)>) {
        let h = http(Fake::with(vec![]));
        let admission = self.admission.borrow();
        let b = self.builder(&h, admission.as_ref());
        let mut events = Vec::new();
        let r = b.rebuild(stale, &mut |p, m| events.push((p, m)));
        (r, events)
    }

    fn build(&self, opts: &BuildOptions) -> Built {
        let (r, _) = self.build_with(online(), &self.recipe(RECIPE), None, opts);
        r.unwrap()
    }

    fn boots_and_kills(&self) -> (usize, u32) {
        let c = self.calls();
        (c.boots.len(), c.kills)
    }

    fn bakes_and_boots(&self) -> (usize, usize) {
        let c = self.calls();
        (c.bakes.len(), c.boots.len())
    }

    fn calls(&self) -> std::sync::MutexGuard<'_, Calls> {
        self.hv.calls.lock().unwrap()
    }

    /// Nothing but committed state is left: no staging, scratch or temp files.
    fn assert_clean(&self) {
        let s = &self.store;
        let empty = |p: PathBuf| {
            let n = std::fs::read_dir(&p).map(|rd| rd.count()).unwrap_or(0);
            assert_eq!(n, 0, "{} is not empty", p.display());
        };
        empty(s.snapshots_dir().join(store::STAGING));
        empty(s.shm().join("staging"));
        empty(self.hv.instances.path().to_path_buf());
        for e in std::fs::read_dir(s.images_dir()).into_iter().flatten() {
            let n = e.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!n.starts_with('.'), "scratch {n} left in images/");
        }
    }
}

fn names(events: &[(BuildPhase, String)]) -> Vec<BuildPhase> {
    let mut v: Vec<BuildPhase> = events.iter().map(|(p, _)| *p).collect();
    v.dedup();
    v
}

#[test]
fn fail_on_log_is_the_snapshot_boots_and_a_bad_regex_is_refused_before_it() {
    let fx = Fx::new();
    let build = |re: &str| {
        let opts = BuildOptions {
            fail_on_log: vec![re.into()],
            ..Default::default()
        };
        fx.build_with(online(), &fx.recipe(RECIPE), None, &opts).0
    };
    let e = build("(").unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument, "{e}");
    assert!(fx.hv.calls.lock().unwrap().boots.is_empty());
    build("^Could not load").unwrap();
    let calls = fx.hv.calls.lock().unwrap();
    assert_eq!(calls.boots[0].fail_on_log.patterns(), ["^Could not load"]);
}

#[test]
fn a_cold_build_bakes_snapshots_and_commits_both_tiers() {
    let fx = Fx::new();
    *fx.hv.game.borrow_mut() = Script::with_chunks(65);
    let (r, events) = fx.build_with(
        online(),
        &fx.recipe(RECIPE),
        None,
        &BuildOptions {
            name: Some("lp-demo".into()),
            ..Default::default()
        },
    );
    let b = r.unwrap();
    use BuildPhase::*;
    assert_eq!(
        names(&events),
        [Resolve, Bake, Boot, Warmup, Settle, Snapshot, Hot, Commit]
    );
    assert!(!b.cached && !b.bake_cached && b.lock_changed);

    assert_eq!(b.downloads, 3, "paper + its vanilla jar + luckperms");

    // The staged server dir.
    let packed = fx.images.packed.borrow();
    let t = &packed[0];
    assert_eq!(t["paper.jar"], String::from_utf8_lossy(&PAPER));
    assert_eq!(t["plugins/a.jar"], "a");
    assert_eq!(t["plugins/LuckPerms-Bukkit-5.5.71.jar"].as_bytes(), LP);
    assert_eq!(t["eula.txt"], "eula=true\n");
    assert_eq!(t["bukkit.yml"], crate::resolved::DEFAULT_BUKKIT_YML);
    let props = &t["server.properties"];
    assert!(
        props.contains("server-port=25565\n") && props.contains("online-mode=false\n"),
        "{props}"
    );
    let launch = propel_proto::guest::LaunchConfig::parse(t[LAUNCH_PATH].as_bytes()).unwrap();
    assert_eq!(launch.network.egress, LaunchEgress::None);
    assert_eq!(fx.images.fscks.get(), 1);

    // The published image and its record.
    let m = &b.manifest;
    let server = &m.artifacts.images[1];
    assert_eq!(server.role, ImageRole::Server);
    let img = PathBuf::from(&server.path);
    let key = b.manifest.artifacts.images[1].path.clone();
    assert!(key.contains("/images/sha256-"), "{key}");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&img).unwrap().permissions().mode() & 0o777,
        0o444
    );
    assert_eq!(server.sha256, sha256_file(&img).unwrap());
    assert!(
        std::fs::read_to_string(&img)
            .unwrap()
            .ends_with("paper-26.3.jar\n"),
        "the bake's output"
    );
    let rootfs = &m.artifacts.images[0];
    assert_eq!(
        (rootfs.path.as_str(), rootfs.sha256),
        (fx.rootfs.path.to_str().unwrap(), fx.rootfs.sha256)
    );

    // The boot: read-only image, recipe egress, warmup ran.
    {
        let calls = fx.calls();
        assert_eq!(calls.bakes.len(), 1);
        assert_eq!(calls.boots.len(), 1);
        assert_eq!(calls.boots[0].server_image, img);
        assert_eq!(calls.boots[0].egress, LaunchEgress::None);
        assert_eq!(calls.boots[0].ready_timeout, READY_TIMEOUT);
        assert!(matches!(calls.boots[0].ready, Ready::Slp));
        assert_eq!((calls.snapshots, calls.kills), (1, 1));
    }

    // The manifest.
    assert_eq!(m.name.as_deref(), Some("lp-demo"));
    assert_eq!(m.state, SnapshotState::Ready);
    assert_eq!(m.fingerprint, fingerprint(&b.manifest_recipe(&fx), &fx.host));
    assert_eq!(m.fingerprint_hash, m.fingerprint.hash().unwrap());
    assert_eq!(m.max_age_s, 7 * 86_400);
    assert_eq!(
        m.expires_at.duration_since(m.created_at),
        SignedDuration::from_secs(7 * 86_400)
    );
    assert_eq!(m.guest.server.protocol, 777);
    assert_eq!(m.guest.up_by_line, None, "it answered a ping");
    assert_eq!(
        (m.guest.server.version.as_str(), m.guest.server.build),
        ("26.3", 273)
    );
    assert_eq!(m.guest.ports.len(), 1);
    assert_eq!(m.guest.ports[0].role, Some(PortRole::Game));
    assert_eq!(m.artifacts.vmstate.bytes, 13);
    assert_eq!(m.artifacts.mem.bytes, 2 * PAGE);
    assert_eq!(m.artifacts.mem.nonzero_bytes, PAGE);
    for k in [
        "resolve_ms",
        "bake_ms",
        "boot_to_ready_ms",
        "warmup_ms",
        "warmup_join_ms",
        "warmup_join_play_ms",
        "warmup_join_unload_ms",
        "warmup_join_hold_ms",
        "settle_ms",
        "pause_ms",
        "snapshot_create_ms",
        "hot_copy_ms",
        "critical_path_ms",
    ] {
        assert!(m.stats.contains_key(k), "stats lack {k}: {:?}", m.stats.keys());
    }
    assert!(!m.stats.contains_key("prep_ms"), "prep = false");
    assert_eq!(snapshots::load(&fx.store, &m.id).unwrap(), *m);

    // Hot tier: tmpfs, byte-exact.
    let hot = m.artifacts.mem.tiers.hot.as_ref().unwrap();
    assert_eq!(hot.kind, HotKind::Tmpfs);
    assert_eq!(std::fs::read(&hot.path).unwrap(), fx.hv.mem);
    // Mounted once, before the bake staged anything: a mount hides what's under it.
    assert_eq!(fx.pool.mounts.get(), 1);
    assert!(
        fx.pool.created.borrow().is_empty(),
        "tmpfs renames the staged file in"
    );
    // Idle hugepages stay in the pool: the snapshot's own hot tier takes them.
    assert!(fx.pool.released.borrow().is_empty());
    // Disk tier: ready, one stored page.
    let disk = m.artifacts.mem.tiers.disk.as_ref().unwrap();
    assert_eq!(disk.state, DiskTierState::Ready);
    assert_eq!(b.disk.as_ref().unwrap().stored_pages, 1);
    assert!(b.timings_ms.contains_key("disk_tier"));
    assert!(
        m.stats.contains_key("disk_tier_ms"),
        "recorded in the committed manifest"
    );

    // The warmup join: the chunks around it are held while it is there, and at last its files are gone.
    assert_eq!(
        fx.hv.calls.lock().unwrap().chunks_held,
        ["hold PropelWarmup 3", "left"]
    );
    let msgs: Vec<&str> = events
        .iter()
        .filter(|(p, _)| *p == Warmup)
        .map(|(_, m)| m.as_str())
        .collect();
    let removed = format!("removed what PropelWarmup left: {}", WARMUP_FILES.join(", "));
    let want = [
        "warmup join as PropelWarmup (protocol 777)",
        "joined in ",
        "running 300 ticks at once, so PropelWarmup's chunks unload",
        &removed,
    ];
    assert_eq!(msgs.len(), 1 + want.len(), "{msgs:?}");
    for (msg, want) in msgs[1..].iter().zip(want) {
        assert!(msg.starts_with(want), "{want:?} in {msgs:?}");
    }
    assert!(
        msgs[2].contains(" for 65 chunks; waiting for PropelWarmup to leave"),
        "{msgs:?}"
    );
    // boot.log: the Paper log (warmup included) and the serial tail.
    let log = std::fs::read_to_string(fx.store.snapshot_dir(&m.id).join(store::BOOT_LOG)).unwrap();
    let mut rest = log.as_str();
    for next in [
        "PropelWarmup left the game",
        "Sprint completed",
        "No tick sprint in progress",
        "Saved the game",
    ] {
        let at = rest
            .find(next)
            .unwrap_or_else(|| panic!("no {next:?} after the others in {log}"));
        rest = &rest[at + next.len()..];
    }
    assert!(log.contains("Done (1.0s)!"), "{log}");
    assert!(log.contains("base was successfully created"), "{log}");
    assert!(log.contains("# serial (tail)\n[    0.1] serial line"), "{log}");
    // The recipe record.
    let rdir = fx.store.recipe_dir(&m.fingerprint.recipe_hash);
    let recipe_json = std::fs::read(rdir.join(store::RECIPE_JSON)).unwrap();
    assert_eq!(Digest::of(&recipe_json), m.fingerprint.recipe_hash);
    let lock: Lock = serde_json::from_slice(&std::fs::read(rdir.join(store::LOCK_JSON)).unwrap()).unwrap();
    assert_eq!(lock, b.lock);
    fx.assert_clean();
}

impl Built {
    /// The resolved recipe this build recorded.
    fn manifest_recipe(&self, fx: &Fx) -> ResolvedRecipe {
        let p = fx
            .store
            .recipe_dir(&self.manifest.fingerprint.recipe_hash)
            .join(store::RECIPE_JSON);
        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
    }
}

#[test]
fn a_second_build_is_cached_and_force_reuses_only_the_bake() {
    let fx = Fx::new();
    let first = fx.build(&BuildOptions::default());
    let (r, events) = fx.build_with(
        online(),
        &fx.recipe(RECIPE),
        Some(&first.lock),
        &BuildOptions::default(),
    );
    let second = r.unwrap();
    assert!(second.cached && !second.lock_changed);
    assert_eq!(second.manifest, first.manifest);
    assert_eq!(second.downloads, 0, "the lock and blobs make it offline");
    assert_eq!(names(&events), [BuildPhase::Resolve, BuildPhase::Commit]);
    assert_eq!(fx.calls().boots.len(), 1);
    assert_eq!(second.timings_ms.keys().collect::<Vec<_>>(), ["resolve"]);

    let forced = fx.build(&BuildOptions {
        force: true,
        ..Default::default()
    });
    assert!(!forced.cached && forced.bake_cached);
    assert_ne!(forced.manifest.id, first.manifest.id);
    assert_eq!(forced.manifest.fingerprint_hash, first.manifest.fingerprint_hash);
    assert_eq!(forced.manifest.artifacts.images, first.manifest.artifacts.images);
    assert_eq!(fx.calls().bakes.len(), 1, "the image is reused");
    assert_eq!(fx.calls().boots.len(), 2);
    assert!(!forced.timings_ms.contains_key("bake"));

    // A cache hit picks the newest.
    assert_eq!(fx.build(&BuildOptions::default()).manifest.id, forced.manifest.id);
}

#[test]
fn a_build_waits_for_a_store_a_removal_holds_and_says_so() {
    let fx = Fx::new();
    let held = fx.store.lock_exclusive().unwrap();
    let note = store_wait_note();
    let (seen, said) = (&fx.seen, &note);
    let (r, events) = std::thread::scope(|sc| {
        // Released once the build says it waits.
        sc.spawn(move || {
            while !seen.lock().unwrap().contains(said) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            drop(held);
        });
        fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default())
    });
    assert!(!r.unwrap().cached);
    assert_eq!(events[0], (BuildPhase::Resolve, note.clone()));
    assert_eq!(events.iter().filter(|(_, m)| *m == note).count(), 1, "said once");
    fx.assert_clean();
}

#[test]
fn a_cache_hit_must_be_restorable_and_eligible() {
    let fx = Fx::new();
    let first = fx.build(&BuildOptions {
        store: propel_proto::api::Store::Memory,
        ..Default::default()
    });
    assert!(first.disk.is_none() && first.manifest.artifacts.mem.tiers.disk.is_none());
    // A memory-only hit is upgraded when the build asks for the disk tier.
    let up = fx.build(&BuildOptions::default());
    assert!(up.cached);
    assert_eq!(up.manifest.id, first.manifest.id);
    assert!(snapshots::disk_ready(&up.manifest));
    assert_eq!(
        snapshots::load(&fx.store, &first.manifest.id).unwrap(),
        up.manifest
    );

    // An evicted hot tier with a disk tier is still a hit (spawn warms it).
    std::fs::remove_file(&up.manifest.artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    assert!(fx.build(&BuildOptions::default()).cached);

    // Lost (memory-only, evicted): rebuilt.
    let mem_only = fx.build(&BuildOptions {
        store: propel_proto::api::Store::Memory,
        force: true,
        ..Default::default()
    });
    for e in snapshots::list(&fx.store).unwrap() {
        if e.id != mem_only.manifest.id {
            snapshots::remove(&fx.store, &e.id, None, &snapshots::hot::PlainDirs).unwrap();
        }
    }
    std::fs::remove_file(&mem_only.manifest.artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    let rebuilt = fx.build(&BuildOptions::default());
    assert!(!rebuilt.cached);

    // A missing image makes it ineligible: rebuilt (and re-baked).
    std::fs::remove_file(&rebuilt.manifest.artifacts.images[1].path).unwrap();
    let bakes = fx.calls().bakes.len();
    let again = fx.build(&BuildOptions::default());
    assert!(!again.cached);
    assert_eq!(fx.calls().bakes.len(), bakes + 1);
}

#[test]
fn a_bake_failure_leaves_nothing_behind() {
    let fx = Fx::new();
    fx.hv.fail.set(Fail::Bake);
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    let e = r.unwrap_err();
    assert_eq!(e.code(), ErrorCode::BootFailed);
    assert!(snapshots::list(&fx.store).unwrap().is_empty());
    let images: Vec<_> = std::fs::read_dir(fx.store.images_dir()).unwrap().collect();
    assert!(images.is_empty(), "no image, no record, no scratch");
    fx.assert_clean();
    assert!(fx.calls().boots.is_empty());
}

#[test]
fn a_boot_or_snapshot_failure_leaves_the_baked_image_and_nothing_else() {
    for fail in [Fail::Boot, Fail::Pause, Fail::Snapshot] {
        let fx = Fx::new();
        fx.hv.fail.set(fail);
        let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
        let e = r.unwrap_err();
        assert!(snapshots::list(&fx.store).unwrap().is_empty(), "{fail:?}: {e}");
        assert_eq!(
            std::fs::read_dir(fx.store.images_dir()).unwrap().count(),
            2,
            "image + record"
        );
        let hot = fx.store.shm().join("hot");
        assert_eq!(std::fs::read_dir(&hot).map(|d| d.count()).unwrap_or(0), 0);
        fx.assert_clean();
        if fail != Fail::Boot {
            assert_eq!(fx.calls().kills, 1, "the VM is gone");
        }
        // The retry reuses the bake.
        fx.hv.fail.set(Fail::None);
        let ok = fx.build(&BuildOptions::default());
        assert!(ok.bake_cached && !ok.cached);
    }
}

#[test]
fn a_failed_warmup_or_prep_kills_the_vm_and_commits_nothing() {
    let fx = Fx::new();
    let text = RECIPE
        .replace("successfully created", "never printed")
        .replace("5s", "300ms");
    let (r, _) = fx.build_with(online(), &fx.recipe(&text), None, &BuildOptions::default());
    let e = r.unwrap_err();
    assert_eq!(e.code(), ErrorCode::ExpectNotMatched, "{e}");
    assert_eq!(fx.calls().kills, 1);
    assert!(snapshots::list(&fx.store).unwrap().is_empty());
    fx.assert_clean();

    // The fake guest's JVM takes no commands, so prep fails like a broken one's would.
    let text = RECIPE.replace("prep = false", "prep = true");
    let (r, _) = fx.build_with(online(), &fx.recipe(&text), None, &BuildOptions::default());
    let e = r.unwrap_err();
    assert!(e.to_string().contains("takes no commands"), "{e}");
    assert_eq!(fx.calls().kills, 2);
    assert!(snapshots::list(&fx.store).unwrap().is_empty());
    fx.assert_clean();

    // One that ends as it settles is no snapshot of a server.
    let text = RECIPE
        .replace("lp creategroup base", "stop")
        .replace(", expect = \"successfully created\"", "")
        .replace("[snapshot]", "[snapshot]\nwarmup_join = false");
    let (r, _) = fx.build_with(online(), &fx.recipe(&text), None, &BuildOptions::default());
    let e = r.unwrap_err();
    assert_eq!(e.code(), ErrorCode::BootFailed, "{e}");
    assert!(
        e.to_string().contains("Paper exited with 0 before the snapshot"),
        "{e}"
    );
    assert_eq!(fx.calls().kills, 3);
    fx.assert_clean();
}

/// Unloading the warmup player's chunks early only spares the restored servers work: a server that
/// can't, or doesn't finish, still gets its snapshot. Its sprint is stopped if it can be, and whoever
/// builds is told.
#[test]
fn a_server_that_cannot_sprint_is_built_all_the_same() {
    for (how, why, stopped) in [
        ("no-ticks", "the server doesn't know `tick sprint 300`", false),
        (
            "stuck",
            "the server wasn't done with `tick sprint 300` after 1 s",
            true,
        ),
        (
            "silent",
            "the server wasn't done with `tick sprint 300` after 1 s",
            false,
        ),
    ] {
        let fx = Fx::new();
        fx.hv.ticks.set(Some(how));
        let (r, msgs) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
        let m = r.unwrap().manifest;
        assert!(m.stats.contains_key("warmup_join_unload_ms"), "{how}");
        let removed = "removed what PropelWarmup left: ";
        assert!(
            msgs.iter().any(|(_, m)| m.starts_with(removed)),
            "{how}: {msgs:?}"
        );
        let told = format!("PropelWarmup's chunks may still be loaded: {why}. ");
        assert!(msgs.iter().any(|(_, m)| m.starts_with(&told)), "{how}: {msgs:?}");
        let log = std::fs::read_to_string(fx.store.snapshot_dir(&m.id).join(store::BOOT_LOG)).unwrap();
        assert_eq!(
            log.contains("Interrupted the current tick sprint"),
            stopped,
            "{how}: {log}"
        );
        assert!(!log.contains("Saved the game"), "{how}: {log}");
        fx.assert_clean();
    }
}

/// Without the chunks around the spawn a server's first player waits a little longer: no reason to have no
/// snapshot, but whoever builds is told.
#[test]
fn a_server_whose_chunks_are_not_held_is_built_all_the_same() {
    for (says, why) in [
        ("ok chunks=81 loaded=9", "only 9 of 81 are loaded so far"),
        (
            "err java.lang.NoSuchMethodException: addTicket",
            "the renew agent failed: java.lang.NoSuchMethodException: addTicket",
        ),
        ("", "the renew agent answered \"\""),
    ] {
        let fx = Fx::new();
        fx.hv.holds.set(says);
        let (r, msgs) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
        let stats = r.unwrap().manifest.stats;
        assert!(stats.contains_key("warmup_join_unload_ms"));
        assert!(!stats.contains_key("warmup_join_hold_ms"), "{stats:?}");
        let told = "the chunks around the spawn may not stay loaded: ";
        let told: Vec<_> = msgs.iter().filter(|(_, m)| m.starts_with(told)).collect();
        assert!(told.len() == 1 && told[0].1.contains(why), "{why}: {msgs:?}");
        fx.assert_clean();
    }
}

/// The agent holds chunks in Paper's own server alone.
#[test]
fn another_server_is_not_asked_to_hold_chunks() {
    let fx = Fx::new();
    std::fs::write(fx.dir.join("server.jar"), b"a server").unwrap();
    let text = "[server]\ntype = \"vanilla\"\njar = \"server.jar\"\neula = true\n\
                [snapshot]\nsettle = \"10ms\"\nprep = false\n";
    let (r, _) = fx.build_with(
        Fake::with(vec![]),
        &fx.recipe(text),
        None,
        &BuildOptions::default(),
    );
    let m = r.unwrap().manifest;
    assert!(m.stats.contains_key("warmup_join_unload_ms"));
    assert!(!m.stats.contains_key("warmup_join_hold_ms"));
    assert_eq!(fx.hv.calls.lock().unwrap().chunks_held, ["left"]);
    fx.assert_clean();
}

/// Where the recipe asks for the warmup join itself, its failures fail the build like a failed warmup line (the VM is
/// killed, nothing is committed); a protocol it doesn't speak, or `warmup_join = false`, skips it.
#[test]
fn the_warmup_join_fails_the_build_or_is_skipped() {
    let fx = Fx::new();
    let asks = &asks_for_the_join(RECIPE);
    let build = |text: &str| fx.build_with(online(), &fx.recipe(text), None, &BuildOptions::default());
    let mut kills = 0;
    let mut failed = |text: &str, want: &str| {
        let (r, _) = build(text);
        let e = r.unwrap_err();
        assert_eq!(e.code(), ErrorCode::BootFailed, "{e}");
        assert!(e.to_string().contains(want), "{e}");
        assert!(
            e.to_string().contains("warmup_join = false"),
            "the fix is named: {e}"
        );
        kills += 1;
        assert_eq!(fx.calls().kills, kills);
        assert!(snapshots::list(&fx.store).unwrap().is_empty());
        fx.assert_clean();
        e
    };

    // Kicked: the reason is in the error, the Paper log since the join in its tail.
    *fx.hv.game.borrow_mut() = Script {
        kick_login: Some(r#"{"text":"You are not white-listed on this server!"}"#.into()),
        ..Script::default()
    };
    let e = failed(asks, "disconnected during login: You are not white-listed");
    match e {
        PropelError::BootFailed { log_tail, .. } => {
            assert!(log_tail.iter().all(|l| !l.contains("Done (")), "{log_tail:?}");
        }
        other => panic!("{other:?}"),
    }
    // Online mode at runtime (a plugin flipping it, say).
    *fx.hv.game.borrow_mut() = Script {
        online: true,
        ..Script::default()
    };
    failed(asks, "online mode");
    // Joined, but Paper never logs the player leaving.
    *fx.hv.game.borrow_mut() = Script::default();
    fx.hv.on_leaving.set(None);
    failed(asks, "Paper didn't log \"PropelWarmup left the game\" within 1 s");
    fx.hv.on_leaving.set(Some(LEFT));
    // The guest can't remove the player's files: the build fails, with the fix named.
    fx.hv.unremovable_player.set(true);
    failed(asks, "removing PropelWarmup's files failed");
    fx.hv.unremovable_player.set(false);
    // A log readiness has no ping to take the protocol from; one that fails is the error.
    *fx.hv.game.borrow_mut() = Script {
        refuse_status: true,
        ..Script::default()
    };
    let log_ready = RECIPE.replace("settle = \"10ms\"", "settle = \"10ms\"\nready = \"log:Done\"");
    failed(&asks_for_the_join(&log_ready), "the server list ping failed");

    // An older protocol: skipped, with a progress line; the files stay (nothing joined).
    *fx.hv.game.borrow_mut() = Script::default();
    fx.hv.protocol.set(765);
    let (r, events) = build(RECIPE);
    let b = r.unwrap();
    assert!(
        events
            .iter()
            .any(|(_, m)| m == "warmup join skipped: protocol 765 predates Minecraft 1.20.5"),
        "{events:?}"
    );
    assert!(!b.manifest.stats.contains_key("warmup_join_ms"));
    assert!(events.iter().all(|(_, m)| !m.contains("removed")), "{events:?}");
    fx.hv.protocol.set(777);

    // Opted out: no join (the same snapshot otherwise, so --force).
    let off = RECIPE.replace("prep = false", "prep = false\nwarmup_join = false");
    let (r, events) = fx.build_with(
        online(),
        &fx.recipe(&off),
        None,
        &BuildOptions {
            force: true,
            ..Default::default()
        },
    );
    let b = r.unwrap();
    assert!(
        events.iter().all(|(_, m)| !m.contains("PropelWarmup")),
        "{events:?}"
    );
    assert!(!b.manifest.stats.contains_key("warmup_join_ms"));
    // An off join is not in the recipe hash at all; an on one is.
    let rec = b.manifest_recipe(&fx);
    assert!(!rec.snapshot.warmup_join);
    let json = String::from_utf8(rec.canonical_json()).unwrap();
    assert!(!json.contains("warmup_join"), "{json}");
    // With the log readiness and a working ping, the join takes the protocol from the ping;
    // a server that saved nothing for the player leaves nothing to remove.
    fx.hv.saves_player.set(false);
    let (r, events) = build(&log_ready);
    r.unwrap();
    for want in [
        "warmup join as PropelWarmup (protocol 777)",
        "PropelWarmup left nothing",
    ] {
        assert!(events.iter().any(|(_, m)| m == want), "{want}: {events:?}");
    }
}

/// `recipe`, asking for the warmup join itself.
fn asks_for_the_join(recipe: &str) -> String {
    recipe.replace("prep = false", "prep = false\nwarmup_join = true")
}

fn kicks(reason: &str) -> Script {
    Script {
        kick_login: Some(json!({ "text": reason }).to_string()),
        ..Script::default()
    }
}

/// The default turned it on, and it only makes the first real join quicker. What the server did to the player decides
/// whether it goes on as it is, or is started again to be rid of it.
#[test]
fn a_server_that_the_warmup_player_cannot_join_is_built_without_it() {
    let normal = Script::default;
    type Set = fn(&FakeHv);
    let nothing: Set = |_| ();
    let log_ready = RECIPE.replace("settle = \"10ms\"", "settle = \"10ms\"\nready = \"log:Done\"");
    for (game, set, recipe, why, boots) in [
        (
            kicks("\u{a7}cYou are not\nwhite-listed!."),
            nothing,
            RECIPE,
            "disconnected during login: You are not white-listed!",
            1,
        ),
        // It answers `list`, but nobody knows what.
        (
            kicks("no"),
            |hv| hv.ticks.set(Some("own-list")),
            RECIPE,
            "disconnected during login: no",
            2,
        ),
        // Something of the player that was there before can't be removed.
        (
            kicks("no"),
            |hv| hv.unremovable_player.set(true),
            RECIPE,
            "disconnected during login: no",
            2,
        ),
        (
            Script {
                online: true,
                ..normal()
            },
            nothing,
            RECIPE,
            "online mode",
            2,
        ),
        (
            normal(),
            |hv| hv.on_leaving.set(None),
            RECIPE,
            "Paper didn't log \"PropelWarmup left the game\"",
            2,
        ),
        (
            normal(),
            |hv| hv.unremovable_player.set(true),
            RECIPE,
            "removing PropelWarmup's files failed",
            2,
        ),
        (
            Script {
                refuse_status: true,
                ..normal()
            },
            nothing,
            &log_ready,
            "the server list ping failed",
            1,
        ),
    ] {
        let fx = Fx::new();
        *fx.hv.game.borrow_mut() = game;
        set(&fx.hv);
        let (r, events) = fx.build_with(online(), &fx.recipe(recipe), None, &BuildOptions::default());
        let m = r.unwrap().manifest;
        let said = warmup_join::said(&m);
        let problem = said.problem.unwrap();
        assert!(problem.contains(why) && !said.required, "{problem}");
        // What a tool needs that says it in its own words.
        let detail = said.detail.unwrap();
        assert!(detail.contains(why) && !detail.contains("warmup"), "{detail}");
        assert!(!detail.ends_with('.') && problem.contains(&detail), "{problem}");
        assert_eq!(said.reason.as_deref(), Some("failed"));
        assert!(
            problem.contains("waits some seconds longer") && problem.contains("`warmup_join = false`"),
            "{problem}"
        );
        assert!(events.contains(&(BuildPhase::Warmup, problem)), "{events:?}");
        assert_eq!(fx.boots_and_kills(), (boots as usize, boots), "{why}");
        assert_eq!(fx.calls().snapshots, 1);
        let again = "starting the server again without the warmup join";
        assert_eq!(
            events.iter().any(|(_, m)| m.starts_with(again)),
            boots == 2,
            "{why}"
        );
        assert!(
            m.stats.keys().all(|k| !k.starts_with("warmup_join")),
            "{:?}",
            m.stats
        );
        // As long as a server does that is to have none.
        assert!(m.stats["settle_ms"].as_f64().unwrap() >= 20.0);
        fx.assert_clean();
    }
}

/// A plugin may keep the line that the player left back. The server says that the connection is gone all the same, and
/// then that nobody is there.
#[test]
fn a_warmup_player_whose_leaving_is_not_told_has_left_all_the_same() {
    let fx = Fx::new();
    let cut = "PropelWarmup lost connection: Disconnected";
    fx.hv.on_leaving.set(Some(cut));
    let (r, events) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    let m = r.unwrap().manifest;
    assert_eq!(warmup_join::said(&m).problem, None, "{events:?}");
    assert!(m.stats.contains_key("warmup_join_ms"));
    assert_eq!(fx.boots_and_kills(), (1, 1));
    // As long as the server doesn't say that nobody is there, the player may be.
    fx.hv.ticks.set(Some("own-list"));
    let force = BuildOptions {
        force: true,
        ..Default::default()
    };
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &force);
    let problem = warmup_join::said(&r.unwrap().manifest).problem.unwrap();
    assert!(
        problem.contains("didn't log \"PropelWarmup left the game\""),
        "{problem}"
    );
    fx.assert_clean();
}

/// It goes on by now, and answers. But a plugin that stops everybody at each join is worth a failed build, whose log
/// has Paper's dump of what it was at.
#[test]
fn a_server_that_stood_still_during_the_warmup_join_fails_the_build() {
    let fx = Fx::new();
    let watchdog = "The server has not responded for 10 seconds! Creating thread dump";
    fx.hv.on_leaving.set(Some(watchdog));
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    match r.unwrap_err() {
        PropelError::BootFailed { message, log_tail } => {
            assert!(message.contains("main thread stood still"), "{message}");
            let said = |l: &String| l.starts_with("paper: ") && l.contains(watchdog);
            assert!(log_tail.iter().any(said), "{log_tail:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fx.boots_and_kills(), (1, 1));
    fx.assert_clean();
}

/// The server that is in the snapshot was never joined, so its own log says nothing of what went wrong.
#[test]
fn the_log_of_a_server_ended_for_its_warmup_join_is_kept() {
    let fx = Fx::new();
    let culprit = "Could not pass event PlayerQuitEvent to Gate";
    fx.hv.on_leaving.set(Some(culprit));
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    let m = r.unwrap().manifest;
    assert_eq!(fx.boots_and_kills(), (2, 2));
    assert!(warmup_join::said(&m).problem.unwrap().contains("boot.log"));
    let log = std::fs::read_to_string(fx.store.snapshot_dir(&m.id).join(store::BOOT_LOG)).unwrap();
    let (its_own, before) = log.split_once("# the warmup join that failed").unwrap();
    assert!(!its_own.contains(culprit) && before.contains(culprit), "{log}");
}

/// That is no matter of the visit any more: whatever else is wrong with it, a restored one would do no better.
#[test]
fn a_server_that_answers_nobody_after_the_warmup_join_fails_the_build() {
    let dies = || Script {
        dies: true,
        ..kicks("shutting down")
    };
    for (game, ticks) in [
        (dies(), None),
        (kicks("no"), Some("silent")),
        (kicks("no"), Some("hung")),
    ] {
        let fx = Fx::new();
        *fx.hv.game.borrow_mut() = game;
        // Whatever comes after `list` may be an answer to it.
        fx.hv.on_leaving.set(None);
        fx.hv.ticks.set(ticks);
        let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
        let e = r.unwrap_err();
        assert_eq!(e.code(), ErrorCode::BootFailed, "{ticks:?}: {e}");
        assert!(e.to_string().contains("disconnected during login"), "{e}");
        assert_eq!(fx.boots_and_kills(), (1, 1));
        assert!(snapshots::list(&fx.store).unwrap().is_empty());
        fx.assert_clean();
    }
}

/// Who asks for the join later has it tried again, and a rebuild knows who asked.
#[test]
fn a_snapshot_without_the_warmup_join_is_none_for_a_recipe_that_asks_for_it() {
    let mut fx = Fx::new();
    let asks = asks_for_the_join(RECIPE);
    let named = BuildOptions {
        name: Some("demo".into()),
        ..Default::default()
    };
    let build = |text: &str| fx.build_with(online(), &fx.recipe(text), None, &named);
    *fx.hv.game.borrow_mut() = kicks("no");
    let first = build(RECIPE).0.unwrap();
    assert!(build(RECIPE).0.unwrap().cached, "the default is content with it");
    let (r, events) = build(&asks);
    r.unwrap_err();
    let why = "was made without the warmup join, which the recipe asks for";
    assert!(events.iter().any(|(_, m)| m.contains(why)), "{events:?}");

    *fx.hv.game.borrow_mut() = Script::default();
    let second = build(&asks).0.unwrap();
    assert!(!second.cached && second.manifest.stats.contains_key("warmup_join_ms"));
    assert_eq!(second.manifest.fingerprint, first.manifest.fingerprint);
    let said = |id: &str| warmup_join::said(&snapshots::load(&fx.store, id).unwrap());
    let id = &second.manifest.id;
    assert!(said(id).required && said(id).problem.is_none());
    // As it was asked for last.
    for (text, is_required) in [(RECIPE, false), (&*asks, true)] {
        let b = build(text).0.unwrap();
        assert!(b.cached && b.manifest.id == *id);
        assert_eq!(said(id).required, is_required);
    }
    *fx.hv.game.borrow_mut() = kicks("no");
    fx.host.vmm.version = "1.19.0".into();
    let e = fx.rebuild(&second.manifest).0.unwrap_err();
    assert!(e.to_string().contains("warmup_join = false"), "{e}");
    let b = fx.rebuild(&first.manifest).0.unwrap();
    assert!(warmup_join::said(&b.manifest).problem.is_some());
}

/// The fake answers a ping only where the recipe waits for one.
#[test]
fn a_snapshot_whose_build_got_no_answer_to_a_ping_says_by_which_line_it_went() {
    let fx = Fx::new();
    let mute = RECIPE.replace("settle = \"10ms\"", "settle = \"10ms\"\nready = \"log:Done\"");
    let mute = mute.replace("prep = false", "prep = false\nwarmup_join = false");
    let (r, _) = fx.build_with(online(), &fx.recipe(&mute), None, &BuildOptions::default());
    let m = r.unwrap().manifest;
    assert_eq!(m.guest.up_by_line.as_deref(), Some("Done"));
}

#[test]
fn bad_inputs_fail_before_anything_runs() {
    let fx = Fx::new();
    let (r, _) = fx.build_with(
        online(),
        &fx.recipe(RECIPE),
        None,
        &BuildOptions {
            name: Some("snp_x".into()),
            ..Default::default()
        },
    );
    assert_eq!(r.unwrap_err().code(), ErrorCode::InvalidArgument);
    // Refused when parsed or when built, never booted.
    let refused = |text: &str| match Recipe::from_toml(text, None) {
        Err(e) => e,
        Ok(recipe) => fx
            .build_with(online(), &recipe, None, &BuildOptions::default())
            .0
            .unwrap_err(),
    };
    let e = refused(&RECIPE.replace("eula = true", "eula = false"));
    assert_eq!(e.code(), ErrorCode::RecipeInvalid);
    assert!(e.to_string().contains("eula"), "{e}");
    let e = refused(&RECIPE.replace("eula = true\n", ""));
    assert_eq!(e.code(), ErrorCode::RecipeInvalid);
    assert!(e.to_string().contains("eula"), "{e}");
    let e = refused(&RECIPE.replace("settle = \"10ms\"", "settle = \"10ms\"\nready = \"log:(\""));
    assert_eq!(e.code(), ErrorCode::RecipeInvalid);
    assert!(fx.calls().boots.is_empty() && fx.calls().bakes.is_empty());
    // --locked without a lock.
    let (r, _) = fx.build_with(
        online(),
        &fx.recipe(RECIPE),
        None,
        &BuildOptions {
            locked: true,
            ..Default::default()
        },
    );
    assert!(r.is_err());
    assert!(fx.calls().bakes.is_empty());
}

#[test]
fn a_server_without_a_done_line_is_built_and_no_figure_made_up() {
    for (no_done, said) in [
        (
            false,
            [
                "baked: Paper Done in 8.0 s, exit 0",
                "ready in 1.5 s (Paper Done 1.0 s)",
            ],
        ),
        (true, ["baked: Paper up in 9.0 s, exit 0", "ready in 1.5 s"]),
    ] {
        let fx = Fx::new();
        fx.hv.no_done.set(no_done);
        let (r, events) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
        let figure = r.unwrap().manifest.stats["paper_done_s"].clone();
        assert_eq!(figure.is_null(), no_done, "{figure}");
        for line in said {
            assert!(events.iter().any(|(_, m)| m == line), "{line}: {events:?}");
        }
    }
}

#[test]
fn a_log_ready_condition_and_extra_ports_reach_the_vm() {
    let fx = Fx::new();
    let text = RECIPE.replace(
        "settle = \"10ms\"",
        "settle = \"10ms\"\nready = \"log:Timings Reset\"",
    ) + "[network]\nports = [8123]\n";
    let (r, _) = fx.build_with(
        online(),
        &fx.recipe(&text),
        None,
        &BuildOptions {
            max_age_s: Some(60),
            ..Default::default()
        },
    );
    let b = r.unwrap();
    let calls = fx.calls();
    // The bake's too: in a server without `Done (` it says that it is up.
    for ready in [&calls.boots[0].ready, &calls.bakes_ready[0]] {
        assert!(matches!(ready, Ready::Log(re) if re.as_str() == "Timings Reset"));
    }
    assert_eq!(calls.boots[0].extra_ports, [8123]);
    let ports: Vec<(u16, Option<PortRole>)> = b
        .manifest
        .guest
        .ports
        .iter()
        .map(|p| (p.guest, p.role.clone()))
        .collect();
    assert_eq!(ports, [(25565, Some(PortRole::Game)), (8123, None)]);
    assert_eq!(b.manifest.max_age_s, 60);
}

#[test]
fn the_recipe_name_is_the_default_and_the_flag_wins() {
    let fx = Fx::new();
    let text = format!("name = \"from-recipe\"\n{RECIPE}");
    let (r, _) = fx.build_with(online(), &fx.recipe(&text), None, &BuildOptions::default());
    assert_eq!(r.unwrap().manifest.name.as_deref(), Some("from-recipe"));
    let (r, _) = fx.build_with(
        online(),
        &fx.recipe(&text),
        None,
        &BuildOptions {
            name: Some("flag".into()),
            force: true,
            ..Default::default()
        },
    );
    assert_eq!(r.unwrap().manifest.name.as_deref(), Some("flag"));
}

#[test]
fn names_properties_and_dumpe2fs() {
    for ok in ["lp-demo", "a", "a.b_c-1", "snp", &"x".repeat(63)] {
        check_name(ok).unwrap();
    }
    for bad in ["", ".hidden", "snp_01", "Upper", "a b", "a/b", &"x".repeat(64)] {
        assert_eq!(
            check_name(bad).unwrap_err().code(),
            ErrorCode::InvalidArgument,
            "{bad:?}"
        );
    }
    // `dumpe2fs -h` (e2fsprogs 1.47) header lines.
    let out = "dumpe2fs 1.47.0 (5-Feb-2023)\nFilesystem volume name:   propel-server\n\
               Block count:              93184\nReserved block count:     0\n\
               Free blocks:              16113\nBlock size:               4096\n";
    assert_eq!(fs_bytes(out), Some(93184 * 4096));
    assert_eq!(fs_bytes("Block count: 1\n"), None);
    assert_eq!(fs_bytes("Block count: x\nBlock size: 4096\n"), None);
}

/// The real e2fsprogs round trip, where they are installed (CI's Linux jobs).
#[test]
fn e2fs_packs_checks_and_shrinks_with_slack() {
    if crate::tool::e2fsprogs("mke2fs").is_err() || crate::tool::e2fsprogs("resize2fs").is_err() {
        crate::logln!("skipped: no e2fsprogs");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("srv");
    std::fs::create_dir_all(src.join("plugins")).unwrap();
    std::fs::write(src.join("paper.jar"), vec![7u8; 3 << 20]).unwrap();
    let img = d.path().join("img.ext4");
    E2fs.pack(&src, &img, 256).unwrap();
    assert_eq!(std::fs::metadata(&img).unwrap().len(), 256 << 20);
    assert!(E2fs.fsck(&img).unwrap() <= 1);
    let bytes = E2fs.shrink(&img, IMAGE_SLACK_MIB).unwrap();
    assert_eq!(std::fs::metadata(&img).unwrap().len(), bytes);
    assert!(
        ((3 + IMAGE_SLACK_MIB) << 20..256 << 20).contains(&bytes),
        "{bytes}"
    );
    assert!(bytes.is_multiple_of(1 << 20));
    assert!(E2fs.fsck(&img).unwrap() <= 1, "still a clean filesystem");
    // Its directories keep the order that every image has.
    let out = crate::tool::e2fs("dumpe2fs", &["-h".into(), img.display().to_string()], &[0]).unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    let seed = out.lines().find_map(|l| l.strip_prefix("Directory Hash Seed:"));
    assert_eq!(seed.map(str::trim), Some(boot::SERVER_HASH_SEED), "{out}");
}

#[test]
fn e2fs_extracts_a_directory_without_mounting() {
    if crate::tool::e2fsprogs("mke2fs").is_err() || crate::tool::e2fsprogs("debugfs").is_err() {
        crate::logln!("skipped: no e2fsprogs");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("srv");
    std::fs::create_dir_all(src.join("libraries/a/b")).unwrap();
    std::fs::write(src.join("libraries/a/b/x.jar"), b"x").unwrap();
    std::fs::write(src.join("paper.jar"), b"jar").unwrap();
    let img = d.path().join("img.ext4");
    E2fs.pack(&src, &img, 64).unwrap();
    let out = d.path().join("out");
    E2fs.extract(&img, "libraries", &out).unwrap();
    assert_eq!(std::fs::read(out.join("libraries/a/b/x.jar")).unwrap(), b"x");
    assert!(!out.join("paper.jar").exists(), "only the directory asked for");
    // A directory the image lacks is left absent.
    E2fs.extract(&img, "versions", &out).unwrap();
    assert!(!out.join("versions").exists());
}

#[test]
fn a_commit_failure_after_the_hot_copy_removes_it_and_returns_the_pages() {
    let fx = Fx::new();
    fx.break_commit.set(true);
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    assert!(r.is_err());
    assert_eq!(fx.pool.released.borrow().len(), 1, "the pages are handed back");
    let hot = fx.store.shm().join("hot");
    assert_eq!(
        std::fs::read_dir(&hot).unwrap().count(),
        0,
        "no uncommitted hot file"
    );
    assert!(
        std::fs::read_dir(fx.store.shm().join("staging"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn a_checkpoint_of_the_snapshot_is_never_a_cache_hit() {
    let fx = Fx::new();
    let opts = BuildOptions {
        name: Some("a".into()),
        ..Default::default()
    };
    let first = fx.build(&opts);
    // `propel-engine snap --name <the recipe's name>`: same fingerprint, name and max_age, newer,
    // and restorable — but mid-game.
    let id = crate::store::snapshot_id();
    let hot_kind = first
        .manifest
        .artifacts
        .mem
        .tiers
        .hot
        .as_ref()
        .unwrap()
        .kind
        .clone();
    let hot = fx.store.hot_path(&hot_kind, &id);
    std::fs::copy(
        &first.manifest.artifacts.mem.tiers.hot.as_ref().unwrap().path,
        &hot,
    )
    .unwrap();
    let staging = fx.store.snapshot_staging("op_ckpt");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::copy(
        fx.store
            .snapshot_dir(&first.manifest.id)
            .join(crate::store::VMSTATE),
        staging.join(crate::store::VMSTATE),
    )
    .unwrap();
    let m = crate::checkpoint::manifest(
        &first.manifest,
        crate::checkpoint::Captured {
            id: id.clone(),
            name: first.manifest.name.clone().unwrap(),
            instance: "ins_01JQ8000000000000000000001",
            vmstate: first.manifest.artifacts.vmstate.clone(),
            mem_bytes: first.manifest.artifacts.mem.bytes,
            nonzero_bytes: first.manifest.artifacts.mem.nonzero_bytes,
            hot_kind,
            hot_path: &hot,
            plan: crate::checkpoint::PLANS[0],
            changed_bytes: 0,
            log_offset: None,
            guest_uptime_ms: None,
            slot: 0,
            metadata_version: 1,
            timings: BTreeMap::new(),
            now: Timestamp::now(),
        },
    )
    .unwrap();
    snapshots::commit(&fx.store, &staging, &m).unwrap();
    assert!(
        crate::eligibility::check(&m, &fx.host, Timestamp::now(), &FsProbe).is_eligible(),
        "the checkpoint itself is restorable"
    );
    let again = fx.build(&opts);
    assert!(again.cached);
    assert_eq!(
        again.manifest.id, first.manifest.id,
        "the build's own, not the checkpoint"
    );
}

#[test]
fn a_cache_hit_needs_the_same_name_and_lifetime() {
    let fx = Fx::new();
    let named = |n: &str, max_age_s| BuildOptions {
        name: Some(n.into()),
        max_age_s,
        ..Default::default()
    };
    let first = fx.build(&named("a", None));
    let renamed = fx.build(&named("b", None));
    assert!(
        !renamed.cached && renamed.bake_cached,
        "another name is another snapshot"
    );
    assert_eq!(renamed.manifest.name.as_deref(), Some("b"));
    let shorter = fx.build(&named("a", Some(3600)));
    assert!(!shorter.cached, "another max_age is another snapshot");
    assert_eq!(shorter.manifest.max_age_s, 3600);
    let again = fx.build(&named("a", None));
    assert!(again.cached);
    assert_eq!(again.manifest.id, first.manifest.id);
    assert_eq!(fx.calls().bakes.len(), 1);
}

#[test]
fn a_build_says_why_the_snapshot_of_its_name_is_not_reused() {
    let mut fx = Fx::new();
    let named = |max_age_s| BuildOptions {
        name: Some("a".into()),
        max_age_s,
        ..Default::default()
    };
    let why = |fx: &Fx, text: &str, opts: &BuildOptions| {
        let (r, events) = fx.build_with(online(), &fx.recipe(text), None, opts);
        r.unwrap();
        let said = events.into_iter().filter(|(p, m)| {
            assert!(*p == BuildPhase::Resolve || !m.starts_with(BUILDING_AGAIN));
            m.starts_with(BUILDING_AGAIN)
        });
        said.map(|(_, m)| m[BUILDING_AGAIN.len()..].to_owned())
            .collect::<Vec<_>>()
    };
    let none: [&str; 0] = [];
    assert_eq!(why(&fx, RECIPE, &named(None)), none, "the first of its name");
    assert_eq!(why(&fx, RECIPE, &named(None)), none, "a cache hit");
    let forced = BuildOptions {
        force: true,
        ..named(None)
    };
    assert_eq!(why(&fx, RECIPE, &forced), none, "asked for");
    assert_eq!(why(&fx, RECIPE, &BuildOptions::default()), none, "another name");
    assert_eq!(
        why(&fx, RECIPE, &named(Some(3600))),
        ["the snapshot \"a\" was built with another max_age"]
    );
    let other = format!("{RECIPE}\n[vm]\nmemory_mib = 1024\n");
    assert_eq!(
        why(&fx, &other, &named(None)),
        ["the snapshot \"a\" was built from another recipe, or from other versions of what it names"]
    );
    fx.host.host_kernel.release = "7.0.1".into();
    assert_eq!(
        why(&fx, &other, &named(None)),
        ["the snapshot \"a\" was built on another kernel or CPU"]
    );
    // An update changes the kernel too, maybe: what it was is named first.
    fx.host.host_kernel.release = "7.1.0".into();
    fx.host.vmm.version = "9.9.9".into();
    assert_eq!(
        why(&fx, &other, &named(None)),
        ["the snapshot \"a\" was built by another version of the Propel runtime"]
    );
    let edit = |fx: &Fx, f: &dyn Fn(&mut Manifest)| {
        let mut m = snapshots::list(&fx.store)
            .unwrap()
            .into_iter()
            .filter_map(snapshots::Entry::ok)
            .filter(|m| m.name.as_deref() == Some("a"))
            .min_by(snapshots::newest_first)
            .unwrap();
        f(&mut m);
        snapshots::write_manifest(&fx.store, &m).unwrap();
    };
    edit(&fx, &|m| m.expires_at = m.created_at);
    assert_eq!(why(&fx, &other, &named(None)), ["the snapshot \"a\" expired"]);
    edit(&fx, &|m| m.state = SnapshotState::Invalid);
    assert_eq!(
        why(&fx, &other, &named(None)),
        ["the snapshot \"a\" can't be restored any more"]
    );
}

#[test]
fn max_age_is_checked_before_anything_runs() {
    let fx = Fx::new();
    for bad in [0, 59, 1 << 53] {
        let (r, events) = fx.build_with(
            online(),
            &fx.recipe(RECIPE),
            None,
            &BuildOptions {
                max_age_s: Some(bad),
                ..Default::default()
            },
        );
        let e = r.unwrap_err();
        assert_eq!(e.code(), ErrorCode::InvalidArgument, "{bad}: {e}");
        assert!(e.to_string().contains("--max-age"), "{e}");
        assert!(events.is_empty());
    }
    check_max_age(60).unwrap();
}

#[test]
fn a_paper_that_exits_by_itself_fails_the_bake() {
    let fx = Fx::new();
    fx.hv.fail.set(Fail::BakeExit);
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    match r.unwrap_err() {
        PropelError::BootFailed { message, log_tail } => {
            assert!(message.contains("Paper exited 1 during the bake"), "{message}");
            let (vm, server) = (
                "serial: propel-guest-init: powering off",
                "paper: [ERROR] plugin crashed",
            );
            assert_eq!(log_tail, [vm, server]);
        }
        other => panic!("{other:?}"),
    }
    fx.hv.fail.set(Fail::BakeStarved);
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    let e = r.unwrap_err();
    let details = e.details().unwrap();
    assert_eq!(details["lacked_memory"], true, "{details}");
    assert_eq!(
        details["server_log"],
        serde_json::json!(["[ERROR] plugin crashed"])
    );
    let e = e.to_string();
    assert!(
        e.contains("ran out of memory: it has 1024 MiB; set a larger"),
        "{e}"
    );
    assert_eq!(
        std::fs::read_dir(fx.store.images_dir()).unwrap().count(),
        0,
        "nothing cached"
    );
    assert!(fx.calls().boots.is_empty());
    fx.assert_clean();
}

#[test]
fn concurrent_builds_of_one_recipe_bake_once() {
    let fx = Fx::new();
    let first = fx.build(&BuildOptions::default());
    let image = Path::new(&first.manifest.artifacts.images[1].path);
    let key = Digest::from_file_stem(&image.file_stem().unwrap().to_string_lossy()).unwrap();
    // Another build holds the key's bake lock until this one waits for it.
    let held = crate::fsx::try_lock_file(&fx.store.bake_lock(&key))
        .unwrap()
        .unwrap();
    let seen = Arc::clone(&fx.seen);
    let other = std::thread::spawn(move || {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < end
            && !seen
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.starts_with("waiting for another build"))
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(held);
    });
    let (r, events) = fx.build_with(
        online(),
        &fx.recipe(RECIPE),
        Some(&first.lock),
        &BuildOptions {
            force: true,
            ..Default::default()
        },
    );
    other.join().unwrap();
    let b = r.unwrap();
    assert!(b.bake_cached, "the waiter finds the image the holder baked");
    let bake: Vec<&str> = events
        .iter()
        .filter(|(p, m)| *p == BuildPhase::Bake && !m.starts_with("direct launch unavailable"))
        .map(|(_, m)| m.as_str())
        .collect();
    assert!(
        bake[0].starts_with("waiting for another build baking image"),
        "{bake:?}"
    );
    assert!(bake[1].starts_with("cached image"), "{bake:?}");
    assert_eq!(fx.calls().bakes.len(), 1);

    // The holder may itself wait for room for a long time: a build waiting behind it is still
    // cancelled when its client goes away.
    let _held = crate::fsx::try_lock_file(&fx.store.bake_lock(&key))
        .unwrap()
        .unwrap();
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (f, seen) = (Arc::clone(&flag), Arc::clone(&fx.seen));
    let canceller = std::thread::spawn(move || {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < end
            && seen
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.starts_with("waiting for another build"))
                .count()
                < 2
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        f.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let (r, _) = crate::boot::with_cancel(flag, || {
        fx.build_with(
            online(),
            &fx.recipe(RECIPE),
            Some(&first.lock),
            &BuildOptions {
                force: true,
                ..Default::default()
            },
        )
    });
    canceller.join().unwrap();
    let e = r.unwrap_err();
    assert!(
        e.to_string().contains("while waiting for another build's bake"),
        "{e}"
    );
    assert_eq!(fx.calls().bakes.len(), 1);
}

#[test]
fn guest_ports_lead_with_the_game_port() {
    let fx = Fx::new();
    let b = fx.build(&BuildOptions::default());
    assert_eq!(b.manifest.guest.ports.len(), 1);
    assert_eq!(b.manifest.guest.ports[0].guest, GAME_PORT);
}

#[test]
fn a_broken_image_after_the_bake_is_never_published() {
    for step in ["fsck", "shrink"] {
        let fx = Fx::new();
        fx.images.broken.set(Some(step));
        let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
        let e = r.unwrap_err();
        assert!(
            e.to_string()
                .contains(if step == "fsck" { "e2fsck" } else { "resize2fs" }),
            "{e}"
        );
        assert_eq!(
            std::fs::read_dir(fx.store.images_dir()).unwrap().count(),
            0,
            "{step}"
        );
        assert!(fx.calls().boots.is_empty());
        fx.assert_clean();
    }
}

#[test]
fn a_stale_snapshot_rebuilds_offline_from_its_stored_recipe() {
    let mut fx = Fx::new();
    let first = fx.build(&BuildOptions {
        name: Some("lp".into()),
        ..Default::default()
    });
    // A Firecracker upgrade makes it stale; the rebuild needs no network and reuses the bake.
    fx.host.vmm.version = "1.19.0".into();
    let (r, events) = fx.rebuild(&first.manifest);
    let rebuilt = r.unwrap();
    assert!(!rebuilt.cached && rebuilt.bake_cached && !rebuilt.lock_changed);
    assert_eq!(rebuilt.downloads, 0);
    assert_eq!(rebuilt.lock, first.lock);
    assert!(!names(&events).contains(&BuildPhase::Resolve));
    let m = &rebuilt.manifest;
    assert_ne!(m.id, first.manifest.id);
    assert_eq!(m.fingerprint.vmm.version, "1.19.0");
    assert_eq!(m.fingerprint.recipe_hash, first.manifest.fingerprint.recipe_hash);
    assert_eq!(m.artifacts.images, first.manifest.artifacts.images);
    assert_eq!(
        (m.name.as_deref(), m.max_age_s),
        (Some("lp"), first.manifest.max_age_s)
    );
    assert!(snapshots::disk_ready(m), "the stale snapshot's store is kept");
    assert_eq!(fx.calls().bakes.len(), 1);
    fx.assert_clean();

    // Rebuilding the same stale snapshot again is a cache hit on the new one.
    let (again, _) = fx.rebuild(&first.manifest);
    let again = again.unwrap();
    assert!(again.cached);
    assert_eq!(again.manifest.id, m.id);

    // A recipe dir that doesn't hash to its name is refused; a missing one is not_found.
    let dir = fx.store.recipe_dir(&first.manifest.fingerprint.recipe_hash);
    let json = dir.join(store::RECIPE_JSON);
    let mut r: serde_json::Value = serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
    r["vm"]["vcpus"] = serde_json::json!(6);
    std::fs::write(&json, serde_json::to_vec(&r).unwrap()).unwrap();
    let e = fx.rebuild(&first.manifest).0.unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(
        e.to_string().contains("doesn't hash to its directory's name"),
        "{e}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
    let e = fx.rebuild(&first.manifest).0.unwrap_err();
    assert_eq!(e.code(), ErrorCode::NotFound);
    assert!(
        e.to_string().contains("rebuild it with `propel-engine build`"),
        "{e}"
    );
}

#[test]
fn the_daemons_builds_commit_a_pending_disk_tier_and_finish_it_after() {
    use std::sync::atomic::AtomicBool;
    let fx = Fx::new();
    fx.defer.set(true);
    let b = fx.build(&BuildOptions::default());
    let m = &b.manifest;
    assert!(b.disk.is_none() && !b.timings_ms.contains_key("disk_tier"));
    assert!(snapshots::disk_pending(m) && !snapshots::disk_ready(m));
    assert_eq!(
        snapshots::load(&fx.store, &m.id).unwrap(),
        *m,
        "committed pending"
    );
    // A cache hit while pending stays pending (the job that writes it is the caller's).
    let again = fx.build(&BuildOptions::default());
    assert!(again.cached && snapshots::disk_pending(&again.manifest));

    // Cancelled: no chunk file is left, the manifest still says pending.
    let e = snapshots::finish_disk_tier(&fx.store, &m.id, &AtomicBool::new(true), &snapshots::compress_now)
        .unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    let dir = fx.store.snapshot_dir(&m.id);
    assert!(!dir.join(store::MEM_CHUNKS).exists() && !dir.join(store::MEM_INDEX).exists());
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.contains(".tmp")), "{names:?}");
    assert!(snapshots::disk_pending(
        &snapshots::load(&fx.store, &m.id).unwrap()
    ));

    // A restore (admitted, its VM not yet mapping the tier) holding the tier: the job waits for
    // it, and stops when it is cancelled, never waiting on the restore.
    let held = crate::fsx::lock_file_shared(&snapshots::tier_lock_path(&fx.store, &m.id)).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let job = {
        let (store, id, cancel) = (fx.store.clone(), m.id.clone(), cancel.clone());
        std::thread::spawn(move || {
            snapshots::finish_disk_tier(&store, &id, &cancel, &snapshots::compress_now)
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!job.is_finished(), "waits for the tier");
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let e = job.join().unwrap().unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    drop(held);
    assert!(snapshots::disk_pending(
        &snapshots::load(&fx.store, &m.id).unwrap()
    ));

    // Finished: ready, and a hot-tier change made meanwhile is kept (the manifest is reloaded).
    let mut changed = snapshots::load(&fx.store, &m.id).unwrap();
    changed.stats.insert("marker".into(), serde_json::json!(1));
    snapshots::write_manifest(&fx.store, &changed).unwrap();
    let r = snapshots::finish_disk_tier(
        &fx.store,
        &m.id,
        &AtomicBool::new(false),
        &snapshots::compress_now,
    )
    .unwrap();
    assert_eq!(r.stored_pages, 1);
    let done = snapshots::load(&fx.store, &m.id).unwrap();
    assert!(snapshots::disk_ready(&done) && done.stats.contains_key("marker"));
    assert!(done.stats.contains_key("disk_tier_ms"));
    snapshots::verify_chunks(&fx.store, &done).unwrap();
    // Not pending any more.
    let e = snapshots::finish_disk_tier(
        &fx.store,
        &m.id,
        &AtomicBool::new(false),
        &snapshots::compress_now,
    )
    .unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument, "{e}");

    // A memory-only snapshot asked for durability by a deferring build is marked pending.
    let mem = fx.build(&BuildOptions {
        store: propel_proto::api::Store::Memory,
        force: true,
        ..Default::default()
    });
    assert!(mem.manifest.artifacts.mem.tiers.disk.is_none());
    for e in snapshots::list(&fx.store).unwrap() {
        if e.id != mem.manifest.id {
            snapshots::remove(&fx.store, &e.id, None, &snapshots::hot::PlainDirs).unwrap();
        }
    }
    let up = fx.build(&BuildOptions::default());
    assert!(up.cached && snapshots::disk_pending(&up.manifest));
    assert!(snapshots::disk_pending(
        &snapshots::load(&fx.store, &up.manifest.id).unwrap()
    ));

    // Its hot tier gone before the job ran: nothing to compress.
    std::fs::remove_file(&up.manifest.artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    let e = snapshots::finish_disk_tier(
        &fx.store,
        &up.manifest.id,
        &AtomicBool::new(false),
        &snapshots::compress_now,
    )
    .unwrap_err();
    assert!(e.to_string().contains("hot tier is gone"), "{e}");
    // Removed meanwhile: not found.
    snapshots::remove(&fx.store, &up.manifest.id, None, &snapshots::hot::PlainDirs).unwrap();
    let e = snapshots::finish_disk_tier(
        &fx.store,
        &up.manifest.id,
        &AtomicBool::new(false),
        &snapshots::compress_now,
    )
    .unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::NotFound, "{e}");
}

#[test]
fn a_recipes_own_bukkit_yml_is_staged_instead_of_the_default() {
    use crate::resolved::{BUKKIT_YML, Resolution, ResolvedFile};
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let put = |body: &[u8]| {
        let sha = Sha256Hex::of(body);
        let p = store.blob(&sha);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
        sha
    };
    let jar = put(b"jar");
    let mine = b"settings:\n  connection-throttle: 4000\n";
    let text = "[server]\ntype = \"paper@26.3#273\"\neula = true\n[[files]]\nsrc = \"b.yml\"\ndest = \"./bukkit.yml\"\n";
    let recipe = crate::recipe::Recipe::from_toml(text, None).unwrap();
    let res = Resolution {
        files: vec![ResolvedFile {
            dest: crate::recipe::normalize_dest("./bukkit.yml").unwrap(),
            sha256: put(mine),
        }],
        ..Resolution::paper(273, jar)
    };
    let r = ResolvedRecipe::new(&recipe, &res).unwrap();
    let dir = d.path().join("server");
    stage_server_dir(&store, &r, &dir).unwrap();
    assert_eq!(std::fs::read(dir.join(BUKKIT_YML)).unwrap(), mine);
}

// ---- server variants ---------------------------------------------------------------------------

mod variants {
    use super::*;
    use crate::lock::{LockedServer, LockedVanilla};
    use crate::recipe::ServerType;
    use crate::resolved::{
        FORWARDING_SECRET, Library, Resolution, ResolvedFile, ResolvedServer, VELOCITY_TOML,
    };

    fn put(store: &Store, body: &[u8]) -> Sha256Hex {
        store.ingest(body, &crate::store::Check::default()).unwrap().0
    }

    const LAUNCHER: &[u8] = b"fake fabric launcher";
    const LOADER_JAR: &[u8] = b"fabric loader jar";
    const BUNDLED_LIB: &[u8] = b"a library the vanilla bundler unpacks";
    const BUNDLED_VERSION: &[u8] = b"the unbundled vanilla server";
    const VANILLA_JAR: &str = ".fabric/server/26.3-server.jar";
    const LOADER_PATH: &str = "libraries/net/fabricmc/fabric-loader/0.20.1/fabric-loader-0.20.1.jar";
    const LIB_PATH: &str = "libraries/com/example/lib/1.0/lib-1.0.jar";
    const VERSION_PATH: &str = "versions/26.3/server-26.3.jar";
    const SETTLE: &str = "[snapshot]\nsettle = \"10ms\"\nprep = false\n";

    /// A vanilla bundler: its `libraries.list` (naming the loader too, with another digest: the
    /// lock's wins) and `versions.list`.
    fn bundler() -> Vec<u8> {
        let libs = format!(
            "{}\tcom.example:lib:1.0\tcom/example/lib/1.0/lib-1.0.jar\n\
             {}\tnet.fabricmc:fabric-loader:0.20.1\tnet/fabricmc/fabric-loader/0.20.1/fabric-loader-0.20.1.jar\n",
            Sha256Hex::of(BUNDLED_LIB),
            Sha256Hex::of(b"what the bundler would have"),
        );
        let versions = format!("{}\t26.3\t26.3/server-26.3.jar\n", Sha256Hex::of(BUNDLED_VERSION));
        crate::jar::tests::zip(&[
            (crate::jar::LIBRARIES_LIST, libs.as_bytes(), true),
            (crate::jar::VERSIONS_LIST, versions.as_bytes(), true),
        ])
    }

    fn loader_lib() -> Library {
        Library {
            name: "net.fabricmc:fabric-loader:0.20.1".into(),
            sha256: Sha256Hex::of(LOADER_JAR),
        }
    }

    /// What Fabric's launcher leaves in the image, under `dir`.
    fn write_baked(dir: &Path) {
        for (p, body) in [
            (VANILLA_JAR, bundler()),
            (LOADER_PATH, LOADER_JAR.to_vec()),
            (LIB_PATH, BUNDLED_LIB.to_vec()),
            (VERSION_PATH, BUNDLED_VERSION.to_vec()),
        ] {
            let f = dir.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, body).unwrap();
        }
    }

    fn fabric_resolved(store: &Store, text: &str) -> ResolvedRecipe {
        let launcher = put(store, LAUNCHER);
        let res = Resolution {
            server: ResolvedServer {
                kind: ServerType::Fabric,
                version: "26.3".into(),
                build: None,
                sha256: launcher,
                loader: Some("0.20.1".into()),
                installer: Some("1.1.2".into()),
                vanilla: Some(put(store, &bundler())),
                libraries: vec![loader_lib()],
            },
            mods: vec![ResolvedFile {
                dest: "mods/m.jar".into(),
                sha256: put(store, b"a mod"),
            }],
            ..Resolution::paper(1, launcher)
        };
        ResolvedRecipe::new(&Recipe::from_toml(text, None).unwrap(), &res).unwrap()
    }

    const FABRIC: &str = "[server]\ntype = \"fabric@26.3\"\neula = true\nmods = [\"./mods\"]\n";

    fn download_failed(e: PropelError) -> (String, String) {
        match e {
            PropelError::DownloadFailed { url, message } => (url, message),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn verify_fabric_checks_every_file_the_launcher_wrote() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        let r = fabric_resolved(&store, FABRIC);
        let fresh = |name: &str| {
            let t = d.path().join(name);
            write_baked(&t);
            t
        };
        verify_fabric(&store, &r, &fresh("ok")).unwrap();

        let of = |b: &[u8]| Sha256Hex::of(b);
        type Breaks = Box<dyn Fn(&Path)>;
        let cases: Vec<(&str, Breaks, &str, String)> = vec![
            (
                "tampered",
                Box::new(|t: &Path| std::fs::write(t.join(LOADER_PATH), b"tampered").unwrap()),
                LOADER_PATH,
                format!(
                    "has sha256 {}, the lock pins {}; the image was discarded",
                    of(b"tampered"),
                    of(LOADER_JAR)
                ),
            ),
            (
                "no-vanilla",
                Box::new(|t: &Path| std::fs::remove_file(t.join(VANILLA_JAR)).unwrap()),
                VANILLA_JAR,
                "is missing; the image was discarded".into(),
            ),
            (
                "no-bundled",
                Box::new(|t: &Path| std::fs::remove_file(t.join(LIB_PATH)).unwrap()),
                LIB_PATH,
                "is missing".into(),
            ),
            (
                "versions",
                Box::new(|t: &Path| std::fs::write(t.join(VERSION_PATH), b"other").unwrap()),
                VERSION_PATH,
                format!(
                    "has sha256 {}, the lock pins {}",
                    of(b"other"),
                    of(BUNDLED_VERSION)
                ),
            ),
            (
                "extra-lib",
                Box::new(|t: &Path| {
                    std::fs::create_dir_all(t.join("libraries/evil")).unwrap();
                    std::fs::write(t.join("libraries/evil/x.jar"), b"x").unwrap();
                }),
                "libraries/evil/x.jar",
                "is not in the lock or the vanilla jar's lists".into(),
            ),
            (
                "extra-version",
                Box::new(|t: &Path| std::fs::write(t.join("versions/26.3/extra.jar"), b"x").unwrap()),
                "versions/26.3/extra.jar",
                "is not in the lock or the vanilla jar's lists".into(),
            ),
            (
                "symlink",
                Box::new(|t: &Path| {
                    std::fs::remove_file(t.join(LIB_PATH)).unwrap();
                    std::os::unix::fs::symlink(t.join(VERSION_PATH), t.join(LIB_PATH)).unwrap();
                }),
                LIB_PATH,
                "is not a regular file".into(),
            ),
            (
                "dir",
                Box::new(|t: &Path| {
                    std::fs::remove_file(t.join(VERSION_PATH)).unwrap();
                    std::fs::create_dir(t.join(VERSION_PATH)).unwrap();
                }),
                VERSION_PATH,
                "is not a regular file".into(),
            ),
        ];
        for (name, break_it, path, needle) in cases {
            let t = fresh(name);
            break_it(&t);
            let (url, message) = download_failed(verify_fabric(&store, &r, &t).unwrap_err());
            assert_eq!(url, format!("the Fabric bake's {path}"), "{name}");
            assert!(message.contains(&needle), "{name}: {message}");
        }

        // The lock's own inconsistencies are Propel's bugs, not downloads.
        let t = fresh("internal");
        let mut no_vanilla = r.clone();
        no_vanilla.server.vanilla = None;
        let e = verify_fabric(&store, &no_vanilla, &t).unwrap_err();
        assert_eq!(e.code(), ErrorCode::Internal, "{e}");
        let mut not_a_jar = r.clone();
        not_a_jar.server.vanilla = Some(put(&store, b"not a zip"));
        let e = verify_fabric(&store, &not_a_jar, &t).unwrap_err();
        assert_eq!(e.code(), ErrorCode::Internal, "{e}");
        assert!(e.to_string().contains("in the blob store"), "{e}");
        let mut bad_lib = r.clone();
        bad_lib.server.libraries.push(Library {
            name: "not maven".into(),
            sha256: Sha256Hex([1; 32]),
        });
        let e = verify_fabric(&store, &bad_lib, &t).unwrap_err();
        assert!(
            e.to_string().contains("library \"not maven\" has no Maven path"),
            "{e}"
        );
        // Nothing under libraries/ or versions/ at all: the expected files are missing.
        let empty = d.path().join("empty");
        std::fs::create_dir_all(empty.join(".fabric/server")).unwrap();
        std::fs::write(empty.join(VANILLA_JAR), bundler()).unwrap();
        let (url, _) = download_failed(verify_fabric(&store, &r, &empty).unwrap_err());
        assert!(url.starts_with("the Fabric bake's libraries/"), "{url}");
    }

    #[test]
    fn staging_writes_what_each_server_type_reads() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));

        // Velocity: velocity.toml and the forwarding secret; no EULA, no server.properties.
        let jar = put(&store, b"velocity jar");
        let secret = put(&store, b"s3cr3t");
        let mut res = Resolution::paper(615, jar);
        res.server.kind = ServerType::Velocity;
        res.server.version = "3.5.1".into();
        res.secret = Some(secret);
        let text = "[server]\ntype = \"velocity@3.5.1\"\n[server.velocity]\nmotd = \"hi\"\nforwarding_secret_file = \"s.txt\"\n";
        let r = ResolvedRecipe::new(&Recipe::from_toml(text, None).unwrap(), &res).unwrap();
        let dir = d.path().join("velocity");
        stage_server_dir(&store, &r, &dir).unwrap();
        let t = tree(&dir);
        assert_eq!(t["paper.jar"], "velocity jar");
        assert_eq!(t[FORWARDING_SECRET], "s3cr3t");
        assert_eq!(t[VELOCITY_TOML], r.default_files()[VELOCITY_TOML]);
        assert!(t[VELOCITY_TOML].contains("motd = \"hi\""), "{}", t[VELOCITY_TOML]);
        for absent in ["eula.txt", "server.properties", crate::resolved::BUKKIT_YML] {
            assert!(!t.contains_key(absent), "{absent}: {:?}", t.keys());
        }
        let launch = propel_proto::guest::LaunchConfig::parse(t[LAUNCH_PATH].as_bytes()).unwrap();
        assert_eq!(launch.server, propel_proto::guest::GuestServer::Velocity);
        assert_eq!(launch.network.bake, LaunchEgress::None);

        // Fabric: mods, the EULA and properties; no bukkit.yml.
        let r = fabric_resolved(&store, FABRIC);
        let dir = d.path().join("fabric");
        stage_server_dir(&store, &r, &dir).unwrap();
        let t = tree(&dir);
        assert_eq!(t["paper.jar"].as_bytes(), LAUNCHER);
        assert_eq!(t["mods/m.jar"], "a mod");
        assert_eq!(t["eula.txt"], "eula=true\n");
        assert!(t.contains_key("server.properties"));
        assert!(!t.contains_key(crate::resolved::BUKKIT_YML), "{:?}", t.keys());
        let launch = propel_proto::guest::LaunchConfig::parse(t[LAUNCH_PATH].as_bytes()).unwrap();
        assert_eq!(launch.server, propel_proto::guest::GuestServer::Fabric);
        assert_eq!(launch.network.bake, LaunchEgress::Nat);

        // A Paperclip finds its vanilla jar where download-context says.
        let paper = put(&store, &crate::resolve::tests::PAPER);
        let res = Resolution {
            seeds: vec![ResolvedFile {
                dest: crate::lock::paperclip_seed("26.3"),
                sha256: put(&store, VANILLA),
            }],
            ..Resolution::paper(273, paper)
        };
        let r = ResolvedRecipe::new(
            &Recipe::from_toml("[server]\ntype = \"paper@26.3\"\neula = true\n", None).unwrap(),
            &res,
        )
        .unwrap();
        let dir = d.path().join("paper");
        stage_server_dir(&store, &r, &dir).unwrap();
        assert_eq!(std::fs::read(dir.join("cache/mojang_26.3.jar")).unwrap(), VANILLA);
        assert!(dir.join(crate::resolved::BUKKIT_YML).is_file());
    }

    /// A lock around `server`, whose blobs the test put in the store: the build needs no network.
    fn offline_lock(server: LockedServer) -> Lock {
        Lock {
            version: crate::lock::LOCK_VERSION,
            recipe_hash: Digest([0; 32]),
            server,
            plugins: Vec::new(),
            mods: Vec::new(),
            files: Vec::new(),
            secret: None,
            world: None,
        }
    }

    fn fabric_lock(fx: &Fx) -> Lock {
        let launcher = put(&fx.store, LAUNCHER);
        let vanilla = put(&fx.store, &bundler());
        let mut s = LockedServer::managed(
            ServerType::Fabric,
            "26.3",
            None,
            "https://meta.test/v2/versions/loader/26.3/0.20.1/1.1.2/server/jar",
            launcher,
        );
        s.loader = Some("0.20.1".into());
        s.installer = Some("1.1.2".into());
        s.vanilla = Some(LockedVanilla {
            url: "https://piston.test/server.jar".into(),
            sha1: None,
            sha256: vanilla,
        });
        s.libraries = vec![loader_lib()];
        offline_lock(s)
    }

    fn bake_line(events: &[(BuildPhase, String)]) -> String {
        events
            .iter()
            .find(|(p, m)| *p == BuildPhase::Bake && m.starts_with("baking ("))
            .map(|(_, m)| m.clone())
            .unwrap_or_default()
    }

    #[test]
    fn a_fabric_build_bakes_online_and_verifies_the_download() {
        let fx = Fx::new();
        let baked = fx._d.path().join("baked");
        write_baked(&baked);
        *fx.images.baked.borrow_mut() = Some(baked.clone());
        let recipe = fx.recipe(&format!(
            "[server]\ntype = \"fabric@26.3\"\neula = true\n{SETTLE}warmup_join = false\n"
        ));
        let lock = fabric_lock(&fx);
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
        let b = r.unwrap();
        assert_eq!(b.downloads, 0);
        assert_eq!(fx.calls().bake_egress, [LaunchEgress::Nat]);
        assert_eq!(*fx.images.extracts.borrow(), [".fabric", "libraries", "versions"]);
        let line = bake_line(&events);
        assert!(
            line.starts_with("baking (Fabric's launcher downloads the game; egress nat; "),
            "{line}"
        );
        assert!(
            events
                .iter()
                .any(|(_, m)| m == "verifying what Fabric's launcher downloaded"),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|(_, m)| m.starts_with("baked: Fabric Done in ")),
            "{events:?}"
        );
        let m = &b.manifest;
        assert_eq!(m.stats.get("paper_done_s"), Some(&serde_json::Value::Null));
        assert_eq!(
            (&m.guest.server.kind, m.guest.server.build),
            (&ServerType::Fabric, 0),
            "Fabric has no build number"
        );
        let packed = fx.images.packed.borrow();
        assert!(!packed[0].contains_key(crate::resolved::BUKKIT_YML));
        drop(packed);
        fx.assert_clean();

        // What the launcher downloaded must be what the lock pins: else nothing is cached.
        let fx = Fx::new();
        let baked = fx._d.path().join("baked");
        write_baked(&baked);
        std::fs::write(baked.join(LOADER_PATH), b"swapped on the wire").unwrap();
        *fx.images.baked.borrow_mut() = Some(baked);
        let lock = fabric_lock(&fx);
        // The store's record of the build may be what was wrong: it is forgotten.
        crate::resolve::known::record(&fx.store, "https://meta.test/v2", &lock.server);
        let entry = fx.store.servers_index_dir().join("fabric+26.3+0.20.1+1.1.2");
        assert!(entry.is_file());
        let (r, _) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
        let (url, message) = download_failed(r.unwrap_err());
        assert_eq!(url, format!("the Fabric bake's {LOADER_PATH}"));
        assert!(message.contains("the image was discarded"), "{message}");
        assert_eq!(std::fs::read_dir(fx.store.images_dir()).unwrap().count(), 0);
        assert!(!entry.exists());
        assert!(fx.calls().boots.is_empty());
        fx.assert_clean();
    }

    #[test]
    fn a_velocity_build_bakes_offline_and_stops_with_shutdown() {
        let fx = Fx::new();
        let jar = put(&fx.store, b"velocity jar");
        let lock = offline_lock(LockedServer::managed(
            ServerType::Velocity,
            "3.5.1",
            Some(615),
            "https://fill.test/v.jar",
            jar,
        ));
        let recipe = fx.recipe(&format!("[server]\ntype = \"velocity@3.5.1\"\n{SETTLE}"));
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
        let b = r.unwrap();
        assert_eq!(fx.calls().bake_egress, [LaunchEgress::None]);
        assert!(fx.images.extracts.borrow().is_empty(), "only Fabric is verified");
        assert!(
            bake_line(&events).starts_with("baking (Velocity writes its defaults; egress none; "),
            "{events:?}"
        );
        let packed = fx.images.packed.borrow();
        assert!(packed[0].contains_key(VELOCITY_TOML));
        assert!(!packed[0].contains_key("eula.txt"));
        drop(packed);
        assert_eq!(
            b.manifest.stats.get("paper_done_s"),
            Some(&serde_json::json!(1.0))
        );
        assert_eq!(b.manifest.guest.server.build, 615);

        let fx = Fx::new();
        fx.hv.fail.set(Fail::BakeExit);
        let jar = put(&fx.store, b"velocity jar");
        let lock = offline_lock(LockedServer::managed(
            ServerType::Velocity,
            "3.5.1",
            Some(615),
            "https://fill.test/v.jar",
            jar,
        ));
        let (r, _) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
        match r.unwrap_err() {
            PropelError::BootFailed { message, .. } => assert_eq!(
                message,
                "Velocity exited 1 during the bake instead of at Propel's `shutdown`"
            ),
            other => panic!("{other:?}"),
        }
        fx.assert_clean();
    }

    #[test]
    fn paper_bakes_offline_when_seeded_and_online_when_not() {
        // A plugin keeps the bake online: LuckPerms fetches its libraries on its first start.
        let fx = Fx::new();
        let (r, events) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
        r.unwrap();
        assert_eq!(fx.calls().bake_egress, [LaunchEgress::Nat]);
        assert!(
            bake_line(&events).starts_with("baking (Paper starts once; egress nat; "),
            "{events:?}"
        );

        // Managed with no plugin: the seeded Paperclip patches offline (its world is cached, so
        // the bake joins it first).
        let fx = Fx::new();
        fx.hv.bake_serves.set(true);
        let recipe = fx.recipe(
            "[server]\ntype = \"paper@26.3\"\neula = true\n[snapshot]\nsettle = \"10ms\"\nprep = false\n",
        );
        let (r, events) = fx.build_with(online(), &recipe, None, &BuildOptions::default());
        let b = r.unwrap();
        assert_eq!(fx.calls().bake_egress, [LaunchEgress::None]);
        assert!(
            bake_line(&events).starts_with("baking (Paperclip patches the seeded vanilla jar; egress none; "),
            "{events:?}"
        );
        assert_eq!(
            b.manifest.stats.get("paper_done_s"),
            Some(&serde_json::json!(1.0))
        );
        assert_eq!(
            fx.images.packed.borrow()[0]["cache/mojang_26.3.jar"].as_bytes(),
            VANILLA
        );

        // A custom Paper jar with no seeds may need the network on its first start.
        let fx = Fx::new();
        std::fs::write(fx.dir.join("fork.jar"), b"my fork").unwrap();
        let recipe = fx.recipe(&format!(
            "[server]\ntype = \"paper\"\njar = \"fork.jar\"\neula = true\n{SETTLE}warmup_join = false\n"
        ));
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, None, &BuildOptions::default());
        let b = r.unwrap();
        assert_eq!(fx.calls().bake_egress, [LaunchEgress::Nat]);
        assert!(
            bake_line(&events).starts_with("baking (Paper starts once; egress nat; "),
            "{events:?}"
        );
        assert_eq!(b.manifest.guest.server.build, 0, "a custom jar has no build");
        assert_eq!(b.lock.server.jar.as_deref(), Some("fork.jar"));
    }
}

/// On gVisor, prep is skipped (recorded `prep_ms: null`), and the checkpoint's `pages_meta.img`
/// is committed beside the vmstate, its digest in the manifest.
#[test]
fn a_gvisor_build_skips_prep_and_keeps_the_checkpoints_pages_meta() {
    let fx = Fx::new();
    fx.hv.gvisor.set(true);
    // The fake guest's JVM takes no commands: a prep would fail the build.
    let text = RECIPE.replace("prep = false", "prep = true");
    let (r, _) = fx.build_with(online(), &fx.recipe(&text), None, &BuildOptions::default());
    let b = r.unwrap();
    let m = snapshots::load(&fx.store, &b.manifest.id).unwrap();
    // `runsc` writes its own files: nothing is allocated for it.
    assert!(fx.pool.staged.borrow().is_empty() && !m.stats.contains_key("stage_ms"));
    assert_eq!(m.stats.get("prep_ms"), Some(&Value::Null));
    assert!(!m.stats.contains_key("prep_gc_ms"));
    let pm = m.artifacts.pages_meta().unwrap();
    assert_eq!(pm.sha256, Sha256Hex::of(b"pages-meta"));
    assert_eq!(pm.bytes, 10);
    let dir = fx.store.snapshot_dir(&b.manifest.id);
    assert_eq!(
        std::fs::read(dir.join(crate::gvisor::PAGES_META_IMG)).unwrap(),
        b"pages-meta"
    );
    // Without prep asked, nothing is recorded for it.
    let fx = Fx::new();
    fx.hv.gvisor.set(true);
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    let m = snapshots::load(&fx.store, &r.unwrap().manifest.id).unwrap();
    assert!(!m.stats.contains_key("prep_ms"));
    assert!(m.artifacts.pages_meta().is_some());
    // Firecracker's snapshot has none.
    let fx = Fx::new();
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    let m = snapshots::load(&fx.store, &r.unwrap().manifest.id).unwrap();
    assert_eq!(m.artifacts.pages_meta(), None);
}

#[test]
fn every_boot_holds_its_ram_until_the_vm_is_gone_or_never_starts() {
    let fx = Fx::new();
    let built = fx.build(&BuildOptions::default());
    let mib = u64::from(built.manifest.fingerprint.memory_mib);
    // The bake's VM; the snapshot VM (plus the vmstate's 16 MiB) and its staging copy.
    assert_eq!(*fx.pool.rooms.borrow(), [vec![mib], vec![mib + 16, mib]]);
    // Once allocated, the copy's file holds its RAM itself: only the VM's stays held.
    assert_eq!(*fx.pool.staged.borrow(), [(mib, 1)]);
    assert!(built.manifest.stats.contains_key("stage_ms"));
    // Hugepages that nothing holds are left for the hot tier ([`HotEnv::room`] takes them back when
    // it is short).
    assert!(fx.pool.released.borrow().is_empty());
    assert_eq!(fx.pool.held.load(std::sync::atomic::Ordering::SeqCst), 0);

    // A file that is only sized takes its RAM as it is written: held until the VM is gone.
    let fx = Fx::new();
    fx.pool.allocates.set(Some(false));
    fx.build(&BuildOptions::default());
    assert_eq!(*fx.pool.staged.borrow(), [(mib, 2)]);
    assert_eq!(fx.pool.held.load(std::sync::atomic::Ordering::SeqCst), 0);

    // No room for the file after all: the VM goes, and nothing stays behind.
    let fx = Fx::new();
    fx.pool.allocates.set(None);
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    assert_eq!(r.unwrap_err().code(), ErrorCode::CapacityExhausted);
    assert_eq!(fx.calls().boots.len(), 1);
    assert_eq!(fx.calls().snapshots, 0);
    assert_eq!(fx.pool.held.load(std::sync::atomic::Ordering::SeqCst), 0);
    fx.assert_clean();

    let fx = Fx::new();
    fx.pool.refuse_room.set(true);
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    assert_eq!(r.unwrap_err().code(), ErrorCode::CapacityExhausted);
    assert!(
        fx.calls().bakes.is_empty() && fx.calls().boots.is_empty(),
        "nothing forked"
    );
    fx.assert_clean();
}

/// A hugetlbfs host's fixture and its recipe, of a small VM: what is staged on disk is allocated
/// for real.
fn hugetlb_fx() -> (Fx, Recipe) {
    let mut fx = Fx::new();
    fx.hot_kind = HotKind::Hugetlbfs;
    let r = fx.recipe(&format!("{RECIPE}[vm]\nmemory_mib = 1024\n"));
    (fx, r)
}

/// Short of RAM for a copy of the memory beside the VM, the build goes through the store's disk:
/// only the VM's room is held, and the snapshot is the same.
#[cfg(target_os = "linux")]
#[test]
fn a_build_short_of_ram_stages_its_memory_on_disk() {
    let (fx, recipe) = hugetlb_fx();
    *fx.pool.refuse_calls.borrow_mut() = vec![1];
    let (r, events) = fx.build_with(online(), &recipe, None, &BuildOptions::default());
    let b = r.unwrap();
    assert_eq!(
        *fx.pool.rooms.borrow(),
        [vec![1024], vec![1040, 1024], vec![1040]]
    );
    assert!(fx.pool.staged.borrow().is_empty());
    assert!(events.iter().any(|(_, m)| m == crate::staging::ON_DISK));
    // The VM's room went to the hot tier, not back to whoever waits.
    assert_eq!(*fx.pool.taken_over.borrow(), [Some(1040)]);
    assert_eq!(fx.pool.held.load(std::sync::atomic::Ordering::SeqCst), 0);
    let m = snapshots::load(&fx.store, &b.manifest.id).unwrap();
    assert_eq!(m.stats["staging"], "disk");
    assert_eq!(snapshots::hot_state(&m), snapshots::HotState::Present);
    let vmstate = fx.store.snapshot_dir(&m.id).join(store::VMSTATE);
    assert_eq!(std::fs::read(vmstate).unwrap(), b"vmstate-bytes");

    // With room in RAM: the same memory, byte for byte.
    let (ram, recipe) = hugetlb_fx();
    let (r, _) = ram.build_with(online(), &recipe, None, &BuildOptions::default());
    let r = snapshots::load(&ram.store, &r.unwrap().manifest.id).unwrap();
    assert_eq!(r.stats["staging"], "ram");
    assert_eq!(*ram.pool.taken_over.borrow(), [Some(1040)]);
    let hot = |m: &Manifest| std::fs::read(&m.artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    assert!(hot(&m) == hot(&r));
    assert_eq!(m.artifacts.mem.nonzero_bytes, r.artifacts.mem.nonzero_bytes);
}

/// Each VM is told to the room it fills as it starts, so others don't count what it has taken as
/// promised too; the snapshot VM's counts whole again before the VM goes, for its hot tier. Through
/// the gate's admission, as without one.
#[test]
fn a_builds_room_knows_the_vm_that_fills_it() {
    use crate::instance::Reservation;
    for (gvisor, gated) in [(false, false), (false, true), (true, false)] {
        let fx = Fx::new();
        fx.hv.gvisor.set(gvisor);
        if gated {
            *fx.admission.borrow_mut() = Some(crate::daemon::gate::BuildAdmission {
                gate: crate::daemon::gate::Gate::new(),
                deadline: None,
            });
        }
        let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
        r.unwrap();
        let rooms = fx.pool.rooms.borrow().clone();
        let filled = |mib: u64| {
            let bytes = mib << 20;
            Some(match gvisor {
                true => Reservation::Sandbox { bytes, pid: Some(1) },
                false => Reservation::Ram {
                    bytes,
                    fc_pid: Some(1),
                },
            })
        };
        assert_eq!(
            *fx.pool.fills.lock().unwrap(),
            [filled(rooms[0][0]), filled(rooms[1][0]), None],
            "gvisor: {gvisor}, gated: {gated}"
        );
    }
}

/// The hot tier refused for room once the VM is gone: a build that may wait does, says so, and
/// takes over its VM's room then; one that may not is refused with nothing left behind.
#[cfg(target_os = "linux")]
#[test]
fn a_booted_build_waits_for_its_hot_tiers_room() {
    use crate::daemon::gate::{BuildAdmission, Gate, deadline};
    let (fx, recipe) = hugetlb_fx();
    fx.pool.refuse_hot.set(1);
    // Its deadline has passed by then: the finished boot still isn't thrown away at once.
    *fx.admission.borrow_mut() = Some(BuildAdmission {
        gate: Gate::new(),
        deadline: deadline(1),
    });
    let (r, events) = fx.build_with(online(), &recipe, None, &BuildOptions::default());
    r.unwrap();
    assert!(
        events
            .iter()
            .any(|(p, m)| *p == BuildPhase::Hot && m == "waiting for room: needs 512 MiB, 0 MiB available")
    );
    assert_eq!(*fx.pool.taken_over.borrow(), [Some(1040)]);
    assert_eq!(fx.pool.held.load(std::sync::atomic::Ordering::SeqCst), 0);

    let (fx, recipe) = hugetlb_fx();
    fx.pool.refuse_hot.set(u32::MAX);
    *fx.admission.borrow_mut() = Some(BuildAdmission {
        gate: Gate::new(),
        deadline: deadline(0),
    });
    let (r, _) = fx.build_with(online(), &recipe, None, &BuildOptions::default());
    assert_eq!(r.unwrap_err().code(), ErrorCode::CapacityExhausted);
    assert_eq!(fx.pool.held.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// The host has the memory for the hot tier, but in pieces: waiting brings nothing. Where servers have something
/// to fall back to, the snapshot is on that, and the build says so; else it is refused.
#[cfg(target_os = "linux")]
#[test]
fn a_build_whose_2_mib_pages_cant_be_made_is_in_small_ones() {
    use crate::backing::BackingDecision;
    use crate::daemon::gate::{BuildAdmission, Gate, deadline};
    use propel_proto::api::MemoryBacking::{Hugetlb2m, Uffd4k};
    let build = |fallback, refuse_hot| {
        let (mut fx, recipe) = hugetlb_fx();
        fx.backing = BackingDecision {
            fallback,
            way_out: fallback.is_none().then(|| "ask for less".into()),
            ..BackingDecision::only(Hugetlb2m, "")
        };
        fx.pool.in_pieces.set(true);
        fx.pool.refuse_hot.set(refuse_hot);
        *fx.admission.borrow_mut() = Some(BuildAdmission {
            gate: Gate::new(),
            // One that has nothing to fall back to is refused without a wait.
            deadline: fallback.and_then(|_| deadline(1)),
        });
        let (r, events) = fx.build_with(online(), &recipe, None, &BuildOptions::default());
        assert_eq!(fx.pool.held.load(std::sync::atomic::Ordering::SeqCst), 0);
        (fx, r, events)
    };
    let hot_line = |events: &[(BuildPhase, String)], what: &str| {
        let mut lines = events.iter().filter(|(p, _)| *p == BuildPhase::Hot);
        lines.any(|(_, m)| m.contains(what))
    };
    let (fx, r, events) = build(Some(Uffd4k), 0);
    let m = snapshots::load(&fx.store, &r.unwrap().manifest.id).unwrap();
    let hot = m.artifacts.mem.tiers.hot.as_ref().unwrap();
    assert_eq!(hot.kind, HotKind::Tmpfs);
    assert_eq!(Path::new(&hot.path), fx.store.hot_path(&HotKind::Tmpfs, &m.id));
    assert_eq!(std::fs::read(&hot.path).unwrap(), fx.hv.mem);
    assert!(!fx.store.hot_path(&HotKind::Hugetlbfs, &m.id).exists());
    assert!(
        hot_line(&events, "the host could make only 40 of 576 2 MiB pages"),
        "{events:?}"
    );
    assert!(hot_line(&events, crate::backing::IN_SMALL_PAGES), "{events:?}");
    assert!(!hot_line(&events, "waiting for room"), "{events:?}");
    // It took over its VM's room all the same.
    assert_eq!(*fx.pool.taken_over.borrow(), [Some(1040)]);
    assert_eq!(m.artifacts.mem.tiers.disk.unwrap().state, DiskTierState::Ready);

    // Where the small ones have no room at first, it waits for that.
    let (_fx, r, events) = build(Some(Uffd4k), 1);
    r.unwrap();
    assert!(hot_line(&events, "waiting for room"), "{events:?}");

    let (fx, r, _) = build(None, 0);
    let e = r.unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);
    assert!(
        e.to_string().contains("40 of 576 2 MiB pages; ask for less"),
        "{e}"
    );
    fx.assert_clean();
}

#[test]
fn a_build_short_of_ram_is_refused_where_the_disk_is_no_help() {
    // No room for the VM either: refused by what it is short of then, no space taken.
    let (fx, recipe) = hugetlb_fx();
    *fx.pool.refuse_calls.borrow_mut() = vec![1, 2];
    let (r, _) = fx.build_with(online(), &recipe, None, &BuildOptions::default());
    let e = r.unwrap_err();
    assert!(
        matches!(e, PropelError::CapacityExhausted { need: 1040, .. }),
        "{e}"
    );
    assert!(fx.calls().boots.is_empty());
    fx.assert_clean();

    // A tmpfs hot tier (a 4 KiB host's, gVisor's) is the copy in RAM itself: never on disk.
    let fx = Fx::new();
    *fx.pool.refuse_calls.borrow_mut() = vec![1];
    let (r, _) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    assert_eq!(r.unwrap_err().code(), ErrorCode::CapacityExhausted);
    assert_eq!(fx.pool.rooms.borrow().len(), 2);
}

/// The daemon's build waits for room in its capacity gate: each VM's admission says once, in
/// its own phase and before that VM's first line, what it waits for, and the build goes on once
/// a release lets it in. Past the request's deadline the refusal is the build's own shortfall,
/// with nothing forked or left behind; without one it is refused at once, silently.
#[test]
fn a_build_waits_for_room_for_each_vm_until_its_deadline() {
    use crate::daemon::gate::{BuildAdmission, Gate, deadline};
    let fx = Fx::new();
    let gate = Gate::new();
    *fx.admission.borrow_mut() = Some(BuildAdmission {
        gate: gate.clone(),
        deadline: deadline(10_000),
    });
    // The bake's first try and the snapshot VM's first try are refused, room freeing meanwhile.
    *fx.pool.refuse_calls.borrow_mut() = vec![0, 2];
    *fx.pool.frees.borrow_mut() = Some(gate.clone());
    let (r, events) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    r.unwrap();
    let rooms = fx.pool.rooms.borrow().clone();
    assert_eq!(rooms.len(), 4, "{rooms:?}");
    let waits: Vec<(BuildPhase, &str)> = events
        .iter()
        .filter(|(_, m)| m.starts_with("waiting for room"))
        .map(|(p, m)| (*p, m.as_str()))
        .collect();
    let line = |parts: &[u64]| {
        format!(
            "waiting for room: needs {} MiB, 0 MiB available",
            parts.iter().sum::<u64>()
        )
    };
    assert_eq!(
        waits,
        [
            (BuildPhase::Bake, line(&rooms[0]).as_str()),
            (BuildPhase::Boot, line(&rooms[2]).as_str())
        ]
    );
    let at = |f: &dyn Fn(&str) -> bool| events.iter().position(|(_, m)| f(m)).unwrap();
    assert!(at(&|m| m.starts_with("waiting")) < at(&|m| m.starts_with("baking (")));
    assert!(at(&|m| m == line(&rooms[2])) < at(&|m| m == "booting the snapshot VM"));
    assert_eq!(gate.waiters(), 0);

    // Never room: refused at its deadline with its own shortfall, nothing forked.
    let fx = Fx::new();
    fx.pool.refuse_room.set(true);
    *fx.admission.borrow_mut() = Some(BuildAdmission {
        gate: gate.clone(),
        // Long enough for a busy host to get to its first try.
        deadline: deadline(1000),
    });
    let t = std::time::Instant::now();
    let (r, events) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    let e = r.unwrap_err();
    assert!(t.elapsed() >= std::time::Duration::from_millis(900));
    let first = fx.pool.rooms.borrow()[0].iter().sum::<u64>();
    assert!(
        matches!(e, PropelError::CapacityExhausted { need, available: 0, .. } if need == first),
        "{e}"
    );
    let waits = events.iter().filter(|(_, m)| m.starts_with("waiting")).count();
    assert_eq!(waits, 1);
    assert!(fx.calls().bakes.is_empty() && fx.calls().boots.is_empty());
    fx.assert_clean();

    // `wait_capacity_ms: 0`: one try, nothing said.
    let fx = Fx::new();
    fx.pool.refuse_room.set(true);
    *fx.admission.borrow_mut() = Some(BuildAdmission {
        gate: gate.clone(),
        deadline: deadline(0),
    });
    let (r, events) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    assert_eq!(r.unwrap_err().code(), ErrorCode::CapacityExhausted);
    assert_eq!(fx.pool.rooms.borrow().len(), 1);
    assert!(!events.iter().any(|(_, m)| m.starts_with("waiting")));
    assert_eq!(
        (
            gate.waiters(),
            fx.pool.held.load(std::sync::atomic::Ordering::SeqCst)
        ),
        (0, 0)
    );
}

/// `init_on_free=1` is for `prep`: a boot that gets none does without.
#[test]
fn only_a_boot_that_is_prepped_zeroes_its_freed_memory() {
    for (prep, fast) in [(false, true), (true, false)] {
        let fx = Fx::new();
        let recipe = fx.recipe(&RECIPE.replace("prep = false", &format!("prep = {prep}")));
        // The fake guest has no JVM to prep: that build ends there, its boots behind it.
        let (r, _) = fx.build_with(online(), &recipe, None, &BuildOptions::default());
        assert_eq!(r.is_ok(), !prep);
        // The bake never gets one, whatever the recipe says.
        assert_eq!(fx.calls().fast_boots, [true, fast], "prep = {prep}");
    }
}

/// What slows a boot down is said while it happens, by the phase that waits for it.
#[test]
fn a_slow_boot_says_why_in_the_builds_output() {
    let fx = Fx::new();
    fx.hv.note.set(Some("slower than usual"));
    let (r, events) = fx.build_with(online(), &fx.recipe(RECIPE), None, &BuildOptions::default());
    r.unwrap();
    let at = |phase, text: &str| {
        let mut all = events.iter();
        all.position(|(p, m)| *p == phase && m.starts_with(text)).unwrap()
    };
    let bake = (at(BuildPhase::Bake, "baking ("), at(BuildPhase::Bake, "slower"));
    let boot = (at(BuildPhase::Boot, "booting"), at(BuildPhase::Boot, "slower"));
    assert!(
        bake.0 < bake.1 && bake.1 < at(BuildPhase::Bake, "baked:"),
        "{events:?}"
    );
    assert!(
        boot.0 < boot.1 && boot.1 < at(BuildPhase::Boot, "ready in"),
        "{events:?}"
    );
}

/// Patched Paperclips: direct launch, single-boot builds and the base world cache.
mod fast {
    use super::*;
    use crate::lock::{LockedServer, LockedVanilla};
    use crate::recipe::ServerType;

    const SNAP: &str = "[snapshot]\nsettle = \"10ms\"\nprep = false\n";

    /// A lock pinning the patchable Paperclip fixture (and its vanilla jar `vanilla`), both in
    /// the store: the build needs no network.
    fn paper_lock(fx: &Fx, clip: &crate::paperclip::tests::Fixture, vanilla: Option<&Path>) -> Lock {
        let jar = fx.store.put_blob_file(&clip.clip).unwrap().0;
        let v = fx
            .store
            .put_blob_file(vanilla.unwrap_or(&clip.vanilla))
            .unwrap()
            .0;
        let mut s = LockedServer::managed(
            ServerType::Paper,
            "26.3",
            Some(273),
            "https://fill.test/paper.jar",
            jar,
        );
        s.vanilla = Some(LockedVanilla {
            url: "https://piston.test/server.jar".into(),
            sha1: None,
            sha256: v,
        });
        Lock {
            version: crate::lock::LOCK_VERSION,
            recipe_hash: Digest([0; 32]),
            server: s,
            plugins: Vec::new(),
            mods: Vec::new(),
            files: Vec::new(),
            secret: None,
            world: None,
        }
    }

    fn plugin(fx: &Fx, name: &str, yml: &str) {
        crate::jar::tests::write_jar(
            &fx.dir.join("plugins"),
            name,
            &[("plugin.yml", yml.as_bytes(), true)],
        );
    }

    fn launch_of(packed: &BTreeMap<String, String>) -> LaunchConfig {
        LaunchConfig::parse(packed[LAUNCH_PATH].as_bytes()).unwrap()
    }

    fn has(events: &[(BuildPhase, String)], what: &str) -> bool {
        events.iter().any(|(_, m)| m.contains(what))
    }

    #[test]
    fn a_patchable_paperclip_builds_with_one_boot() {
        let fx = Fx::new();
        let clip = crate::paperclip::tests::fixture();
        let lock = paper_lock(&fx, &clip, None);
        let recipe = fx.recipe(&format!("[server]\ntype = \"paper@26.3\"\neula = true\n{SNAP}"));
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
        let b = r.unwrap();
        assert!(fx.calls().bakes.is_empty(), "no bake boot");
        assert_eq!(fx.calls().boots.len(), 1);
        assert!(has(&events, "patched Paper once (3 files"), "{events:?}");
        assert!(has(&events, "single boot: no bake"), "{events:?}");
        assert!(b.timings_ms.contains_key("patch") && b.timings_ms.contains_key("image"));
        assert!(!b.timings_ms.contains_key("bake"));
        assert_eq!(b.manifest.stats["image"], serde_json::json!("first_start"));
        assert_eq!(b.manifest.stats["direct_launch"], serde_json::json!(true));
        {
            let packed = fx.images.packed.borrow();
            let p = &packed[0];
            assert_eq!(p["versions/1.0/paper-1.0.jar"].as_bytes(), clip.paper);
            assert_eq!(p["libraries/org/b/b-1.jar"], "library b");
            assert!(!p.contains_key("paper.jar") && !p.contains_key("cache/mojang_26.3.jar"));
            let l = launch_of(p);
            let d = l.java.direct.as_ref().unwrap();
            assert_eq!(d.main_class, "org.bukkit.craftbukkit.Main");
            assert_eq!(d.classpath[0], "versions/1.0/paper-1.0.jar");
            assert_eq!(l.java.args.last().unwrap(), "--enable-native-access=ALL-UNNAMED");
            // The unbaked image pins the seed a volume's first start generates its world from.
            let r = b.manifest_recipe(&fx);
            let key = r.bake_key_with(&fx.host.assets_hash, &l, ImageKind::FirstStart);
            let seed = pinned_seed(&r).unwrap();
            assert!(
                p["server.properties"].contains(&format!("level-seed={seed}\n")),
                "{}",
                p["server.properties"]
            );
            assert_eq!(
                b.manifest.artifacts.images[1].path,
                fx.store.image(&key).to_string_lossy()
            );
        }

        // Again: the patched tree and the image are reused.
        let (r, events) = fx.build_with(
            Fake::with(vec![]),
            &recipe,
            Some(&lock),
            &BuildOptions {
                force: true,
                ..Default::default()
            },
        );
        let b = r.unwrap();
        assert!(has(&events, "patched Paper cached (direct launch)"), "{events:?}");
        assert!(has(&events, "cached image"), "{events:?}");
        assert!(b.bake_cached && !b.timings_ms.contains_key("patch"));
        assert_eq!(fx.images.packed.borrow().len(), 1);
        fx.assert_clean();

        // A recipe's own seed stays the only one.
        let fx = Fx::new();
        let lock = paper_lock(&fx, &clip, None);
        let recipe = fx.recipe(&format!(
            "[server]\ntype = \"paper@26.3\"\neula = true\n[server.properties]\nlevel-seed = \"42\"\n{SNAP}"
        ));
        fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default())
            .0
            .unwrap();
        let props = fx.images.packed.borrow()[0]["server.properties"].clone();
        assert_eq!(props.matches("level-seed=").count(), 1, "{props}");
        assert!(props.contains("level-seed=42\n"));
    }

    #[test]
    fn a_custom_paperclips_other_seeds_stay_in_its_image() {
        let fx = Fx::new();
        let clip = crate::paperclip::tests::fixture();
        std::fs::copy(&clip.clip, fx.dir.join("fork.jar")).unwrap();
        let vanilla = std::fs::read(&clip.vanilla).unwrap();
        let extra: &[u8] = b"extra: true\n";
        let recipe = fx.recipe(&format!(
            "[server]\ntype = \"paper\"\njar = \"fork.jar\"\neula = true\nseed_files = [\n\
             {{ dest = \"cache/mojang_26.3.jar\", url = \"https://piston.test/v.jar\", sha256 = \"{}\" }},\n\
             {{ dest = \"config/extra.yml\", url = \"https://seed.test/extra.yml\", sha256 = \"{}\" }},\n]\n\
             {SNAP}warmup_join = false\n",
            Sha256Hex::of(&vanilla),
            Sha256Hex::of(extra),
        ));
        let t = Fake::with(vec![
            ("https://piston.test/v.jar".into(), vec![ok(&vanilla)]),
            ("https://seed.test/extra.yml".into(), vec![ok(extra)]),
        ]);
        let (r, events) = fx.build_with(t, &recipe, None, &BuildOptions::default());
        r.unwrap();
        assert!(has(&events, "single boot: no bake"), "{events:?}");
        let p = &fx.images.packed.borrow()[0];
        // Only the vanilla jar Paperclip would have patched goes; every other seed stays.
        assert_eq!(p["config/extra.yml"], "extra: true\n", "{:?}", p.keys());
        assert!(!p.contains_key("cache/mojang_26.3.jar") && !p.contains_key("fork.jar"));
        assert!(launch_of(p).java.direct.is_some());
    }

    #[test]
    fn a_paperclip_that_cant_be_patched_bakes_the_classic_way() {
        let fx = Fx::new();
        let clip = crate::paperclip::tests::fixture();
        // The vanilla jar the lock pins isn't the one the Paperclip names.
        let other = fx._d.path().join("other.jar");
        std::fs::write(&other, b"another vanilla").unwrap();
        let lock = paper_lock(&fx, &clip, Some(&other));
        let recipe = fx.recipe(&format!(
            "[server]\ntype = \"paper@26.3\"\neula = true\n{SNAP}warmup_join = false\n"
        ));
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
        let b = r.unwrap();
        assert!(
            has(&events, "direct launch unavailable (its vanilla jar sha256:"),
            "{events:?}"
        );
        assert_eq!(fx.calls().bakes.len(), 1);
        let p = &fx.images.packed.borrow()[0];
        assert!(p.contains_key("paper.jar") && launch_of(p).java.direct.is_none());
        assert_eq!(b.manifest.stats["image"], serde_json::json!("baked"));
        assert_eq!(b.manifest.stats["direct_launch"], serde_json::json!(false));
    }

    #[test]
    fn single_boot_needs_room_and_no_offline_plugins() {
        let built = |text: &str, snapshot: &str| {
            let fx = Fx::new();
            let clip = crate::paperclip::tests::fixture();
            let lock = paper_lock(&fx, &clip, None);
            plugin(&fx, "a.jar", "name: A\n");
            let recipe = fx.recipe(&format!(
                "[server]\ntype = \"paper@26.3\"\neula = true\n{text}{SNAP}warmup_join = false\n{snapshot}"
            ));
            let (r, events) =
                fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
            r.unwrap();
            let bakes = fx.calls().bakes.len();
            let egress = fx.calls().bake_egress.clone();
            (bakes, egress, events)
        };
        let r_of = |text: &str| built(text, "");
        // Plugins with egress none: baked (online), still started directly.
        let (bakes, egress, events) = r_of("plugins = [\"./plugins\"]\n");
        assert_eq!((bakes, egress), (1, vec![LaunchEgress::Nat]));
        assert!(has(&events, "baking: its plugins may download"), "{events:?}");
        assert!(
            has(&events, "Paper starts directly, patched; egress nat"),
            "{events:?}"
        );
        // With egress nat the snapshot boot can do what the bake would.
        let (bakes, _, events) = r_of("plugins = [\"./plugins\"]\n[network]\negress = \"nat\"\n");
        assert_eq!(bakes, 0, "{events:?}");
        // Unless the recipe asks for the bake.
        let (bakes, _, events) = built(
            "plugins = [\"./plugins\"]\n[network]\negress = \"nat\"\n",
            "bake = true\n",
        );
        assert_eq!(bakes, 1);
        assert!(has(&events, "baking: snapshot.bake asks"), "{events:?}");
        // Or the recipe says that they need no start with egress of their own.
        let (bakes, _, events) = built("plugins = [\"./plugins\"]\n", "bake = false\n");
        assert_eq!(bakes, 0, "{events:?}");
        assert!(has(&events, "single boot: no bake"), "{events:?}");
        // Which gives the first start's writes no more room. The bake it takes then is that same
        // start: without egress.
        let (bakes, egress, events) = built(
            "plugins = [\"./plugins\"]\n[vm]\nrun_mib = 128\n",
            "bake = false\n",
        );
        assert_eq!((bakes, egress), (1, vec![LaunchEgress::None]));
        assert!(has(&events, "vm.run_mib 128 is below the 256 MiB"), "{events:?}");
        // Too little RAM for the first start's writes.
        let (bakes, _, events) = r_of("[vm]\nrun_mib = 128\n");
        assert_eq!(bakes, 1);
        assert!(has(&events, "vm.run_mib 128 is below the 256 MiB"), "{events:?}");
    }

    /// A baked world as the image holds it after the bake: the level, a player's files, the lock.
    fn baked_world(fx: &Fx) -> PathBuf {
        let baked = fx._d.path().join("baked");
        for (f, body) in [
            ("world/level.dat", "lvl"),
            ("world/dimensions/minecraft/overworld/region/r.0.0.mca", "chunks"),
            ("world/players/data/x.dat", "player"),
            ("world/session.lock", "lock"),
        ] {
            let p = baked.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        *fx.images.baked.borrow_mut() = Some(baked.clone());
        baked
    }

    fn world_record(fx: &Fx) -> world::Record {
        let dir = fx.store.worlds_dir();
        let json = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap();
        serde_json::from_slice(&std::fs::read(json).unwrap()).unwrap()
    }

    #[test]
    fn a_plugin_rebuild_reuses_the_pre_joined_base_world() {
        let fx = Fx::new();
        fx.hv.bake_serves.set(true);
        baked_world(&fx);
        let clip = crate::paperclip::tests::fixture();
        let lock = paper_lock(&fx, &clip, None);
        plugin(&fx, "a.jar", "name: A\nmain: a.A\n");
        let recipe = fx.recipe(&format!(
            "plugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n{SNAP}"
        ));
        let force = BuildOptions {
            force: true,
            ..Default::default()
        };
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
        let b = r.unwrap();
        assert_eq!(fx.calls().bake_hooks, 1);
        assert!(
            has(&events, "warmup join as PropelWarmup"),
            "the bake joins first: {events:?}"
        );
        assert!(has(&events, "cached the base world ("), "{events:?}");
        assert!(has(&events, ", pre-joined)"), "{events:?}");
        assert_eq!(b.manifest.stats["image"], serde_json::json!("baked"));
        let rec = world_record(&fx);
        let a = Sha256Hex::of(&std::fs::read(fx.dir.join("plugins/a.jar")).unwrap());
        assert_eq!(rec.plugins.jars, BTreeSet::from([a]));
        assert!(rec.prejoined);
        assert_eq!(rec.dirs, ["world"]);
        // The tar holds the world, never a player's files or the lock.
        let out = fx._d.path().join("unpacked");
        let tar = std::fs::read_dir(fx.store.worlds_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "tar"))
            .unwrap();
        crate::resolve::world::unpack(&tar, &out).unwrap();
        assert!(out.join("world/level.dat").is_file());
        assert!(
            out.join("world/dimensions/minecraft/overworld/region/r.0.0.mca")
                .is_file()
        );
        assert!(!out.join("world/players").exists() && !out.join("world/session.lock").exists());

        // Another plugin: the join generated those chunks without it (a chunk populator would
        // have shaped them), so the world is generated, pre-joined and cached anew.
        plugin(&fx, "b.jar", "name: B\nload: POSTWORLD\n");
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &force);
        r.unwrap();
        assert!(has(&events, "cached the base world ("), "{events:?}");
        let b = Sha256Hex::of(&std::fs::read(fx.dir.join("plugins/b.jar")).unwrap());
        assert_eq!(world_record(&fx).plugins.jars, BTreeSet::from([a, b]));

        // The same plugins again: the world is staged into the image, no pre-join, nothing
        // cached anew.
        let (r, events) = fx.build_with(
            Fake::with(vec![]),
            &fx.recipe(&format!(
                "plugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n{SNAP}\
                 [vm]\nrun_mib = 1024\n"
            )),
            Some(&lock),
            &force,
        );
        r.unwrap();
        assert!(has(&events, "cached base world ("), "{events:?}");
        assert!(!has(&events, "warmup join as PropelWarmup\"") && !has(&events, "cached the base world"));
        {
            let packed = fx.images.packed.borrow();
            let p = packed.last().unwrap();
            assert_eq!(p["world/level.dat"], "lvl");
            assert!(!p.contains_key("world/players/data/x.dat"));
        }
        // All of them have the seed of the server without its plugins.
        let packed = fx.images.packed.borrow();
        let seed = |p: &BTreeMap<String, String>| {
            let props = p["server.properties"].lines();
            let seeds: Vec<_> = props.filter(|l| l.starts_with("level-seed=")).collect();
            assert_eq!(seeds.len(), 1, "{seeds:?}");
            seeds[0].to_owned()
        };
        assert_eq!(packed.len(), 3);
        assert!(packed.iter().all(|p| seed(p) == seed(&packed[0])));
        drop(packed);
        let joins =
            |ev: &[(BuildPhase, String)]| ev.iter().filter(|(_, m)| m.starts_with("warmup join as")).count();
        assert_eq!(joins(&events), 1, "only the snapshot boot's: {events:?}");

        // Without a, the world it ran with is never reused: generated and cached again.
        std::fs::remove_file(fx.dir.join("plugins/a.jar")).unwrap();
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &force);
        r.unwrap();
        assert!(has(&events, "cached the base world ("), "{events:?}");
        assert_eq!(world_record(&fx).plugins.jars, BTreeSet::from([b]));

        // A plugin that loads at STARTUP may shape the world: never cached or reused.
        plugin(&fx, "c.jar", "name: C\nload: STARTUP\n");
        let (r, events) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &force);
        r.unwrap();
        assert!(
            has(
                &events,
                "base world not cached: plugins/c.jar may shape the world: its plugin.yml says load: STARTUP"
            ),
            "{events:?}"
        );
        fx.assert_clean();
    }

    #[test]
    fn a_single_boot_image_stages_the_world_that_a_bake_cached() {
        for seed in ["", "[server.properties]\nlevel-seed = \"42\"\n"] {
            let fx = Fx::new();
            fx.hv.bake_serves.set(true);
            baked_world(&fx);
            let clip = crate::paperclip::tests::fixture();
            let lock = paper_lock(&fx, &clip, None);
            plugin(&fx, "a.jar", "name: A\nmain: a.A\n");
            let text = |egress: &str| {
                fx.recipe(&format!(
                    "plugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n{seed}\
                     [network]\negress = \"{egress}\"\n{SNAP}warmup_join = false\n"
                ))
            };
            let build = |egress: &str| {
                let opts = BuildOptions::default();
                let (r, events) = fx.build_with(Fake::with(vec![]), &text(egress), Some(&lock), &opts);
                (r.unwrap(), events)
            };
            // Offline plugins: a classic bake, its world cached.
            let (_, events) = build("none");
            assert!(has(&events, "cached the base world ("), "{events:?}");
            // Egress nat: single boot, of the same world, whether the recipe names its seed or not.
            let (b, events) = build("nat");
            assert_eq!(b.manifest.stats["image"], serde_json::json!("first_start"));
            assert!(has(&events, "cached base world ("), "{events:?}");
            {
                let packed = fx.images.packed.borrow();
                let props = |i: usize| packed[i]["server.properties"].clone();
                assert_eq!(packed[1]["world/level.dat"], "lvl");
                assert_eq!(props(0), props(1));
                assert_eq!(props(1).matches("level-seed=").count(), 1);
                assert_eq!(props(1).contains("level-seed=42\n"), !seed.is_empty());
            }
            fx.assert_clean();
        }
    }

    #[test]
    fn a_failed_pre_join_fails_the_bake_of_a_recipe_that_asks_for_it() {
        let fx = Fx::new();
        fx.hv.bake_serves.set(true);
        fx.hv.on_leaving.set(None);
        let clip = crate::paperclip::tests::fixture();
        let lock = paper_lock(&fx, &clip, None);
        plugin(&fx, "a.jar", "name: A\n");
        let recipe = fx.recipe(&format!(
            "plugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n{SNAP}warmup_join = true\n"
        ));
        let (r, _) = fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
        let e = r.unwrap_err().to_string();
        assert!(e.contains("didn't log \"PropelWarmup left the game\""), "{e}");
        assert_eq!(fx.bakes_and_boots(), (1, 0));
        assert!(!fx.store.worlds_dir().join("x").exists());
        fx.assert_clean();
    }

    /// The world is kept without the join's chunks. A bake whose server the join may have changed starts over.
    #[test]
    fn a_bake_does_without_a_pre_join_that_fails() {
        let kicks = Script {
            kick_login: Some(r#"{"text":"no"}"#.into()),
            ..Script::default()
        };
        for (game, on_leaving, bakes) in [(kicks, Some(LEFT), 1), (Script::default(), None, 2)] {
            let fx = Fx::new();
            fx.hv.bake_serves.set(true);
            *fx.hv.game.borrow_mut() = game;
            fx.hv.on_leaving.set(on_leaving);
            baked_world(&fx);
            let clip = crate::paperclip::tests::fixture();
            let lock = paper_lock(&fx, &clip, None);
            plugin(&fx, "a.jar", "name: A\n");
            let recipe = fx.recipe(&format!(
                "plugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n{SNAP}"
            ));
            let (r, events) =
                fx.build_with(Fake::with(vec![]), &recipe, Some(&lock), &BuildOptions::default());
            let m = r.unwrap().manifest;
            assert_eq!(fx.calls().bakes.len(), bakes, "{events:?}");
            // The VM that is started for the snapshot tries it itself, once more in vain.
            assert!(warmup_join::said(&m).problem.is_some());
            assert_eq!(fx.calls().boots.len(), bakes);
            assert_eq!(has(&events, "baking again without the warmup join"), bakes == 2);
            assert!(has(&events, "cached the base world ("), "{events:?}");
            assert!(!has(&events, "pre-joined"), "{events:?}");
            fx.assert_clean();
        }
    }
}

#[test]
fn a_server_with_hardly_any_memory_left_is_pointed_out() {
    let of = |available: u64| {
        short_of_memory(&MemInfo {
            total: 984 << 20,
            free: 0,
            available: available << 20,
        })
    };
    let said = of(21).unwrap();
    assert!(said.starts_with(SHORT_OF_MEMORY), "{said}");
    assert!(
        said.contains("only 21 of its 984 MiB") && said.contains("`memory_mib` under [vm]"),
        "{said}"
    );
    assert_eq!(of(TIGHT_MIB), None);
}

mod layers;
