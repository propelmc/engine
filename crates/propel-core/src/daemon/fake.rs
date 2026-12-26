//! An in-memory [`Backend`] with deterministic data: the HTTP layer's tests and the CLI's client
//! tests run against it (feature `testkit`). Every call is recorded; any method can be made to
//! fail with [`FakeState::fail`].

use super::{Backend, OpenBlob};
use crate::digest::Sha256Hex;
use crate::recipe::Plugin;
use crate::resolve::plugins::PluginList;
use crate::{PropelError, Result};
use propel_proto::api::{
    AssetsInfo, BlobCreated, BuildPhase, CheckpointRequest, CheckpointResponse, CheckpointTimings, ClockFrom,
    ClonedFrom, CoolResponse, CooledHot, CreateInstanceRequest, CreateNetworkRequest, CreateSnapshotRequest,
    CreateVolumeRequest, DeleteInstanceResponse, DeleteVolumeResponse, EnvClass, ExecKind, ExecResponse,
    Health, HealthStatus, HibernatePhase, HibernatePlayers, HibernateRequest, HostSummary, HugepageInfo,
    HugepagePolicy, Instance, InstancePort, InstanceState, LoadPluginsRequest, LoadPluginsResponse, LogEvent,
    MemoryBacking, MemoryBackingInfo, MetadataVersion, Network, PortProto, PortRole, PruneRequest,
    PruneResponse, PullRequest, PushRequest, ResetRequest, ResolvePluginsRequest, ResolvePluginsResponse,
    ResolvedPlugin, ShellExecResponse, SlotInfo, Snapshot, Timings, Volume, VolumeLease, VolumeServer,
    WaitMode, WakePolicy, WakeRequest,
};
use propel_proto::plugins;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The snapshot every fake build returns (and the store starts with): the golden manifest.
pub const SNAPSHOT_ID: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";
pub const SNAPSHOT_NAME: &str = "lp-demo";
/// The golden v1 manifest (`tests/golden/manifest-v1.json`).
pub const MANIFEST: &str = include_str!("../../tests/golden/manifest-v1.json");

/// The fake's state, open to tests.
#[derive(Debug, Default)]
pub struct FakeState {
    pub snapshots: Vec<Snapshot>,
    pub instances: Vec<Instance>,
    /// Exited (`crashed`/`failed`) instances, shown with `all`.
    pub exited: Vec<Instance>,
    pub blobs: BTreeMap<Sha256Hex, Vec<u8>>,
    /// The store and the network that `resolve_plugins` resolves with, as the daemon does: what it
    /// downloads is a blob here too. Without one, every Modrinth plugin has a jar ([`plugin_jar`]),
    /// and a URL's is there once it was uploaded.
    pub resolver: Option<(crate::store::Store, Arc<crate::assets::download::Http>)>,
    /// Errors to return, by method name (`"spawn"`, `"build"`, …); kept until removed.
    /// `"kill_flush"` fails the save before an unforced kill of a volume-backed instance.
    pub fail: BTreeMap<&'static str, PropelError>,
    /// `method arg…` per call, in order.
    pub calls: Vec<String>,
    /// The progress a build reports.
    pub build_phases: Vec<(BuildPhase, String)>,
    /// The last build request, as received.
    pub last_build: Option<CreateSnapshotRequest>,
    /// The last spawn request, as received.
    pub last_spawn: Option<CreateInstanceRequest>,
    /// Instances a spawn may add beyond those live (`capacity_exhausted` past it).
    pub capacity: u32,
    /// The Paper log `logs` serves, one line each, from offset 0.
    pub log: Vec<String>,
    /// The next instance's number (ids are deterministic).
    pub next: u32,
    /// Set once a build saw its cancel flag.
    pub build_cancelled: bool,
    /// A build blocks until its cancel flag is set (to test disconnects).
    pub build_blocks: bool,
    /// A spawn waits (as for capacity) until its client goes away ([`crate::boot::cancelled`]).
    pub spawn_blocks: bool,
    /// Set once a spawn saw its client go away.
    pub spawn_cancelled: bool,
    /// The same of a reset.
    pub reset_blocks: bool,
    pub reset_cancelled: bool,
    /// The build id `health` reports (`fake` when unset): a client's handshake compares it.
    pub build_id: Option<String>,
    /// The builds `health` reports in flight.
    pub prepares_in_flight: u32,
    /// The background disk tiers `health` reports still being written.
    pub disk_tiers_pending: u32,
    pub disk_tiers_failed: u32,
    /// `shutdown` panics (once recorded): a shutdown that never finishes.
    pub shutdown_panics: bool,
    pub volumes: Vec<Volume>,
    /// Players connected to each instance (by id): `hibernate` refuses them unless kicking.
    pub players: BTreeMap<String, u32>,
    /// The next volume's number.
    pub next_volume: u32,
    /// Restores (and cold boots) `wake` performed.
    pub wakes: u32,
    /// Set: a wake can't restore, for this reason, and boots the volume.
    pub cold_boot: Option<String>,
    /// What each instance's guest serves as metadata (by id), and its version.
    pub metadata: BTreeMap<String, (Value, u64)>,
    /// The last checkpoint request, as received.
    pub last_checkpoint: Option<CheckpointRequest>,
    /// Set: a checkpoint's forks fail with this (the snapshot and successor still succeed).
    pub fork_error: Option<propel_proto::error::ErrorObject>,
    /// Set: a checkpoint reports this memory plan (default: the fast one, fresh and in RAM).
    pub checkpoint_memory: Option<propel_proto::api::CheckpointMemory>,
    /// The daemon has no object store: push, pull and `prune --remote` are refused.
    pub remote_unset: bool,
    /// Background pushes `health` reports.
    pub pushes_pending: u32,
    /// `Health.memory.short`.
    pub memory_short: bool,
    /// What `health` reports runs instances (the daemon in WSL2 picks gVisor without KVM).
    pub backend: propel_proto::api::BackendId,
}

/// The jar of Modrinth plugin `project` at `version`: its file name and bytes.
pub fn plugin_jar(project: &str, version: &str) -> (String, Vec<u8>) {
    (
        format!("{project}-{version}.jar"),
        format!("the jar of {project} {version}").into_bytes(),
    )
}

/// The store the fake's remote tiers name.
pub const REMOTE_STORE: &str = "https://objects.example.com/propel";

/// The remote tier the fake records on a push or pull.
pub fn remote_tier(id: &str, public: bool) -> Value {
    let mut t = serde_json::json!({
        "state": "ready",
        "store": REMOTE_STORE,
        "key_prefix": format!("snapshots/sha256-{}/{id}", "ab".repeat(32)),
        "format": crate::chunks::FORMAT,
        "page_bytes": crate::chunks::DEFAULT_PAGE_BYTES,
        "compression": crate::chunks::COMPRESSION,
        "index_sha256": "cd".repeat(32),
        "chunks_sha256": "ef".repeat(32),
        "bytes": 381u64 << 20,
    });
    if public {
        t["public"] = Value::Bool(true);
        t["trusted"] = Value::Bool(true);
    }
    t
}

fn tiers_mut(s: &mut Snapshot) -> Option<&mut serde_json::Map<String, Value>> {
    s.manifest
        .get_mut("artifacts")?
        .get_mut("mem")?
        .get_mut("tiers")?
        .as_object_mut()
}

#[derive(Debug, Default)]
pub struct FakeBackend {
    state: Mutex<FakeState>,
    /// The real registry, over a runner that runs nothing.
    groups: std::sync::OnceLock<crate::net::groups::Groups>,
}

/// Waits, as for capacity, until this request's client goes away. Whether it did.
fn client_goes() -> bool {
    let t = std::time::Instant::now();
    while !crate::boot::cancelled() && t.elapsed() < std::time::Duration::from_secs(30) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    crate::boot::cancelled()
}

/// Runs nothing: the fake's network groups keep their state, not rules.
struct Quiet;

impl crate::setup::Runner for Quiet {
    fn run(&self, _: &[&str]) -> Result<()> {
        Ok(())
    }
}

/// The fake snapshot's API object: the golden manifest, eligible, its hot tier present.
pub fn snapshot() -> Snapshot {
    let m: serde_json::Map<String, Value> =
        serde_json::from_str(MANIFEST).expect("the golden manifest parses");
    let mut s = Snapshot::new(m, true, Vec::new());
    s.hot_state = Some("present".into());
    s.bytes = Some(1 << 30);
    s
}

/// The lock every fake build resolves.
pub fn lock() -> crate::lock::Lock {
    crate::lock::Lock {
        version: crate::lock::LOCK_VERSION,
        recipe_hash: crate::digest::Digest([7; 32]),
        server: crate::lock::LockedServer::managed(
            crate::recipe::ServerType::Paper,
            "26.3",
            Some(273),
            "https://fill-data.papermc.io/v1/objects/x/paper-26.3-273.jar",
            Sha256Hex([1; 32]),
        ),
        plugins: Vec::new(),
        mods: Vec::new(),
        secret: None,
        files: Vec::new(),
        world: None,
    }
}

/// Fake instance `n` (deterministic id, slot `n - 1`, ports `25600 + 20 (n - 1)`).
pub fn instance(n: u32, name: Option<String>, snapshot: &str) -> Instance {
    let slot = n.saturating_sub(1);
    Instance {
        id: format!("ins_01JQ8000000000000000000{n:03}"),
        name,
        owner: None,
        snapshot: snapshot.to_owned(),
        snapshot_name: (snapshot == SNAPSHOT_ID).then(|| SNAPSHOT_NAME.to_owned()),
        state: InstanceState::Ready,
        slot: Some(slot),
        backend: Default::default(),
        memory_backing: MemoryBacking::Hugetlb2m,
        memory_backing_reason: None,
        older_snapshot_reason: None,
        ports: vec![InstancePort {
            guest: 25565,
            proto: PortProto::Tcp,
            role: Some(PortRole::Game),
            host: Some(format!("127.0.0.1:{}", 25600 + 20 * slot)),
            direct: Some(format!("10.201.{slot}.2:25565")),
        }],
        clock: None,
        timings_ms: Timings {
            load: Some(8.0),
            step: Some(11.0),
            renew: Some(4.0),
            load_to_slp: Some(60.0),
            api_to_ready: Some(80.0),
            ..Timings::default()
        },
        pid: Some(1000 + n),
        created_at: "2026-12-09T00:00:00Z".into(),
        error: None,
        log_offset: Some(0),
        uffd: None,
        transferred: None,
        cut_off: None,
        volume: None,
        volume_name: None,
        cold_boot_reason: None,
        wake: None,
    }
}

/// Fake volume `n`, cloned from `snapshot`.
pub fn volume(n: u32, name: Option<String>, snapshot: &str) -> Volume {
    Volume {
        id: format!("vol_01JQ9000000000000000000{n:03}"),
        name,
        generation: 0,
        lease: None,
        committed_snapshot: None,
        cloned_from: Some(ClonedFrom {
            snapshot: snapshot.to_owned(),
        }),
        bytes: propel_proto::api::DEFAULT_VOLUME_MIB << 20,
        created_at: "2026-12-09T00:00:00Z".into(),
        server: Some(VolumeServer {
            kind: "paper".into(),
            version: "26.3".into(),
        }),
        instance: None,
    }
}

impl FakeBackend {
    /// A store holding [`snapshot`], room for 4 instances, and a three-line log.
    pub fn new() -> Arc<FakeBackend> {
        Arc::new(FakeBackend {
            state: Mutex::new(FakeState {
                snapshots: vec![snapshot()],
                capacity: 4,
                next: 1,
                build_phases: vec![
                    (BuildPhase::Resolve, "resolving the recipe".into()),
                    (BuildPhase::Boot, "booting".into()),
                ],
                log: vec![
                    "[00:00:01 INFO]: Done (1.0s)!".into(),
                    "[00:00:02 INFO]: joined".into(),
                    "[00:00:03 INFO]: left".into(),
                ],
                ..FakeState::default()
            }),
            groups: std::sync::OnceLock::new(),
        })
    }

    fn groups(&self) -> &crate::net::groups::Groups {
        self.groups.get_or_init(|| {
            crate::net::groups::Groups::new(crate::net::slots::SlotNet::default(), Arc::new(Quiet))
        })
    }

    pub fn state(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// [`Backend::busy`] of state `s` (what `Health.busy` reports too).
    fn busy_in(&self, s: &FakeState) -> bool {
        super::busy_with(
            s.instances.len(),
            s.prepares_in_flight as usize,
            s.disk_tiers_pending + s.pushes_pending,
            !self.groups().is_empty(),
        )
    }

    /// Records `call` and returns the injected failure of `method`, if any.
    fn enter(&self, method: &'static str, call: String) -> Result<MutexGuard<'_, FakeState>> {
        let mut s = self.state();
        s.calls.push(call);
        match s.fail.get(method) {
            Some(e) => Err(e.clone()),
            None => Ok(s),
        }
    }
}

/// Attaches `arg` (an existing volume, or a new one named `arg` cloned from `snapshot`) to
/// `instance`: one writer at a time.
fn attach(s: &mut FakeState, arg: &str, snapshot: &str, instance: &str) -> Result<Volume> {
    if find_volume(&mut s.volumes, arg).is_none() {
        crate::volume::check_name(arg)?;
        let n = s.next_volume + 1;
        s.next_volume = n;
        s.volumes.push(volume(n, Some(arg.to_owned()), snapshot));
    }
    let v = find_volume(&mut s.volumes, arg).expect("present");
    if let Some(other) = &v.instance {
        return Err(PropelError::InUse {
            kind: "volume".into(),
            id: v.id.clone(),
            dependents: vec![other.clone()],
        });
    }
    v.instance = Some(instance.to_owned());
    v.generation += 1;
    v.lease = Some(VolumeLease {
        instance: instance.to_owned(),
        since: now(),
    });
    Ok(v.clone())
}

/// An instance going to sleep: its gateway on its game port's host address, with `on_join`.
fn set_gateway(i: &mut Instance) {
    let address = i.ports.first().and_then(|p| p.host.clone());
    if let Some(w) = i.wake.as_mut() {
        w.gateway = if w.policy.on_join {
            address.or_else(|| i.slot.map(|n| format!("127.0.0.1:{}", 25600 + 20 * n)))
        } else {
            None
        };
    }
}

fn not_found(kind: &str, id: &str) -> PropelError {
    PropelError::NotFound {
        kind: kind.into(),
        id: id.into(),
    }
}

fn find_instance<'a>(all: &'a [Instance], arg: &str) -> Option<&'a Instance> {
    all.iter()
        .find(|i| i.id == arg || i.name.as_deref() == Some(arg))
        .or_else(|| {
            let hits: Vec<&Instance> = all
                .iter()
                .filter(|i| arg.len() >= 8 && i.id.starts_with(arg))
                .collect();
            (hits.len() == 1).then(|| hits[0])
        })
}

fn find_volume<'a>(all: &'a mut [Volume], arg: &str) -> Option<&'a mut Volume> {
    let hits: Vec<usize> = all
        .iter()
        .enumerate()
        .filter(|(_, v)| v.id == arg || v.name.as_deref() == Some(arg))
        .map(|(n, _)| n)
        .collect();
    let at = match hits.as_slice() {
        [one] => Some(*one),
        _ => {
            let pre: Vec<usize> = all
                .iter()
                .enumerate()
                .filter(|(_, v)| arg.len() >= 8 && v.id.starts_with(arg))
                .map(|(n, _)| n)
                .collect();
            (pre.len() == 1).then(|| pre[0])
        }
    };
    at.map(|n| &mut all[n])
}

/// The fake's clock: an RFC 3339 instant that sorts after every fixture's.
fn now() -> String {
    "2026-12-10T00:00:00Z".into()
}

fn snapshot_matches(s: &Snapshot, arg: &str) -> bool {
    let field = |k: &str| s.manifest.get(k).and_then(Value::as_str);
    field("id") == Some(arg)
        || field("name") == Some(arg)
        || (arg.len() >= 8 && field("id").is_some_and(|i| i.starts_with(arg)))
}

impl Backend for FakeBackend {
    fn health(&self) -> Health {
        let s = self.state();
        Health {
            status: HealthStatus::Ok,
            version: env!("CARGO_PKG_VERSION").into(),
            build_id: s.build_id.clone().unwrap_or_else(|| "fake".into()),
            api: propel_proto::API_VERSION,
            backend: s.backend,
            host: HostSummary {
                arch: "x86_64".into(),
                env: EnvClass::BareMetal,
                kernel: "7.0.0".into(),
                cpu: "Fake CPU".into(),
                kvm: true,
            },
            memory_backing: MemoryBackingInfo {
                mode: MemoryBacking::Hugetlb2m,
                reason: "fake".into(),
                instead: None,
            },
            memory: Some(propel_proto::api::MemoryInfo {
                room: Default::default(),
                available_mib: Some(8192),
                promised_mib: 0,
                short: s.memory_short,
                uncounted: None,
            }),
            hugepages: HugepageInfo {
                policy: HugepagePolicy::Dynamic,
                total: 0,
                free: 0,
                reserved: 0,
                baseline: 0,
            },
            slots: SlotInfo {
                total: 8,
                used: u32::try_from(s.instances.len()).unwrap_or(u32::MAX),
                asleep: Some(
                    u32::try_from(
                        s.exited
                            .iter()
                            .filter(|i| i.wake.as_ref().is_some_and(|w| w.gateway.is_some()))
                            .count(),
                    )
                    .unwrap_or(u32::MAX),
                ),
            },
            instances: u32::try_from(s.instances.len()).unwrap_or(u32::MAX),
            prepares_in_flight: s.prepares_in_flight,
            assets: AssetsInfo {
                provider: "fake".into(),
                assets_hash: "sha256:00".into(),
                firecracker: "1.18.0".into(),
                gvisor: None,
            },
            pid: Some(4242),
            max_instances: Some(s.capacity),
            max_asleep: Some(64),
            capacity_waiters: Some(0),
            disk_tiers_pending: Some(s.disk_tiers_pending),
            disk_tiers_failed: Some(s.disk_tiers_failed),
            reconcile: Some(propel_proto::api::ReconcileReport::default()),
            remote: (!s.remote_unset).then(|| propel_proto::api::RemoteInfo {
                store: REMOTE_STORE.into(),
                prefix: String::new(),
                signed: true,
                host_id: "h_0123456789abcdef".into(),
                pushes_pending: s.pushes_pending,
                leases: 0,
            }),
            features: super::features(s.backend),
            busy: Some(self.busy_in(&s)),
        }
    }

    fn open_blob(&self, sha256: &Sha256Hex) -> Result<OpenBlob> {
        let s = self.enter("open_blob", format!("open_blob {sha256}"))?;
        if let Some(data) = s.blobs.get(sha256) {
            return Ok(OpenBlob {
                bytes: data.len() as u64,
                data: Box::new(std::io::Cursor::new(data.clone())),
            });
        }
        let (store, _) = s
            .resolver
            .as_ref()
            .ok_or_else(|| not_found("blob", &format!("sha256:{sha256}")))?;
        let (f, bytes) = store.open_blob(sha256)?;
        Ok(OpenBlob {
            bytes,
            data: Box::new(f),
        })
    }

    fn resolve_plugins(&self, req: &ResolvePluginsRequest) -> Result<ResolvePluginsResponse> {
        let list = PluginList::parse(req)?;
        let mut s = self.enter(
            "resolve_plugins",
            format!("resolve_plugins {}", list.plugins().len()),
        )?;
        if let Some((store, http)) = s.resolver.clone() {
            drop(s);
            return crate::resolve::Resolver {
                http: &http,
                store: &store,
                endpoints: crate::resolve::Endpoints::default(),
                backend: propel_proto::api::BackendId::Firecracker,
            }
            .plugins(&list);
        }
        let mut plugins = Vec::new();
        for p in list.plugins() {
            let (filename, sha256) = match p {
                Plugin::Modrinth { project, version } => {
                    let (name, jar) = plugin_jar(project, version);
                    let sha256 = Sha256Hex::of(&jar);
                    s.blobs.insert(sha256, jar);
                    (Some(name), sha256)
                }
                Plugin::Url { url, sha256 } => (crate::resolve::url_file_name(url), *sha256),
                Plugin::Path { .. } => unreachable!("refused by PluginList::parse"),
            };
            let Some(jar) = s.blobs.get(&sha256) else {
                return Err(crate::assets::download::download_failed(
                    &format!("sha256:{sha256}"),
                    "the fake daemon has no network",
                ));
            };
            plugins.push(ResolvedPlugin {
                filename: filename.unwrap_or_default(),
                sha256: format!("sha256:{sha256}"),
                bytes: jar.len() as u64,
            });
        }
        Ok(ResolvePluginsResponse { plugins })
    }

    fn put_blob(&self, sha256: Sha256Hex, body: &mut dyn Read) -> Result<BlobCreated> {
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes)
            .map_err(|e| PropelError::InvalidArgument(format!("request body: {e}")))?;
        let mut s = self.enter("put_blob", format!("put_blob {sha256}"))?;
        let actual = Sha256Hex::of(&bytes);
        if actual != sha256 {
            return Err(PropelError::InvalidArgument(format!(
                "the body hashes to sha256:{actual}, not the Propel-Sha256 sha256:{sha256}"
            )));
        }
        let n = bytes.len() as u64;
        s.blobs.insert(sha256, bytes);
        Ok(BlobCreated {
            sha256: sha256.to_string(),
            bytes: n,
        })
    }

    fn build(
        &self,
        req: CreateSnapshotRequest,
        progress: &mut dyn FnMut(BuildPhase, String),
        cancel: Arc<AtomicBool>,
    ) -> Result<Snapshot> {
        let (phases, blocks) = {
            let mut s = self.enter("build", "build".into())?;
            s.last_build = Some(req.clone());
            crate::build::fail_on_log(&req.fail_on_log)?;
            (s.build_phases.clone(), s.build_blocks)
        };
        for (p, m) in phases {
            progress(p, m);
        }
        if blocks {
            let t = std::time::Instant::now();
            while !cancel.load(Ordering::SeqCst) && t.elapsed() < std::time::Duration::from_secs(30) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        if cancel.load(Ordering::SeqCst) {
            self.state().build_cancelled = true;
            return Err(crate::boot::stopped("in the fake build"));
        }
        let mut s = snapshot();
        s.lock = Some(serde_json::to_value(lock()).map_err(PropelError::internal)?);
        s.lock_changed = req.lock.is_none();
        s.cached = req.lock.is_some() && !req.force;
        Ok(s)
    }

    fn list_snapshots(&self, bases: bool) -> Result<Vec<Snapshot>> {
        let call = if bases {
            "list_snapshots bases"
        } else {
            "list_snapshots"
        };
        Ok(self.enter("list_snapshots", call.into())?.snapshots.clone())
    }

    fn get_snapshot(&self, arg: &str) -> Result<Snapshot> {
        let s = self.enter("get_snapshot", format!("get_snapshot {arg}"))?;
        s.snapshots
            .iter()
            .find(|x| snapshot_matches(x, arg))
            .cloned()
            .ok_or_else(|| not_found("snapshot", arg))
    }

    fn delete_snapshot(&self, arg: &str, force: bool) -> Result<PruneResponse> {
        let mut s = self.enter("delete_snapshot", format!("delete_snapshot {arg} force={force}"))?;
        let Some(pos) = s.snapshots.iter().position(|x| snapshot_matches(x, arg)) else {
            return Err(not_found("snapshot", arg));
        };
        let id = s.snapshots[pos]
            .manifest
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let deps: Vec<String> = s
            .instances
            .iter()
            .filter(|i| i.snapshot == id)
            .map(|i| i.id.clone())
            .collect();
        if !deps.is_empty() && !force {
            return Err(PropelError::InUse {
                kind: "snapshot".into(),
                id,
                dependents: deps,
            });
        }
        s.instances.retain(|i| i.snapshot != id);
        s.snapshots.remove(pos);
        Ok(PruneResponse {
            removed: vec![id],
            freed_bytes: 1 << 30,
        })
    }

    fn prune(&self, req: &PruneRequest) -> Result<Value> {
        drop(self.enter(
            "prune",
            format!("prune {}", serde_json::to_string(req).unwrap_or_default()),
        )?);
        crate::snapshots::check_prune(req)?;
        if req.remote {
            if self.state().remote_unset {
                return Err(crate::daemon::remote::no_store("`snapshots prune --remote`"));
            }
            let r = propel_proto::api::RemotePruneResponse {
                dry_run: req.dry_run,
                removed: vec![propel_proto::api::RemotePruned {
                    id: "snp_01JQA000000000000000000XPD".into(),
                    key: format!("sha256-{}/snp_01JQA000000000000000000XPD", "ab".repeat(32)),
                    reason: "expired".into(),
                    bytes: 400 << 20,
                    detail: Some("expired at 2026-11-01T00:00:00Z".into()),
                }],
                kept: vec![propel_proto::api::RemotePruned {
                    id: SNAPSHOT_ID.into(),
                    key: format!("sha256-{}/{SNAPSHOT_ID}", "ab".repeat(32)),
                    reason: "leased".into(),
                    bytes: 381 << 20,
                    detail: Some("leased by h_0123456789abcdef".into()),
                }],
                freed_bytes: 400 << 20,
            };
            return serde_json::to_value(r).map_err(PropelError::internal);
        }
        // The real report type, so the wire shape is the real one.
        let r = crate::snapshots::PruneReport {
            dry_run: req.dry_run,
            removed: vec![crate::snapshots::Pruned {
                what: "images/sha256-ab.ext4".into(),
                reason: crate::snapshots::PruneReason::Unreferenced,
                bytes: 1 << 20,
                detail: None,
            }],
            freed_bytes: 1 << 20,
            kept: vec![SNAPSHOT_ID.into()],
            warnings: Vec::new(),
        };
        serde_json::to_value(r).map_err(PropelError::internal)
    }

    fn push_snapshot(&self, arg: &str, req: PushRequest) -> Result<Snapshot> {
        let mut s = self.enter(
            "push_snapshot",
            format!("push_snapshot {arg} drop_local={}", req.drop_local),
        )?;
        if s.remote_unset {
            return Err(crate::daemon::remote::no_store("`snapshots push`"));
        }
        let Some(pos) = s.snapshots.iter().position(|x| snapshot_matches(x, arg)) else {
            return Err(not_found("snapshot", arg));
        };
        let id = s.snapshots[pos].manifest["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let deps: Vec<String> = s
            .instances
            .iter()
            .filter(|i| i.snapshot == id)
            .map(|i| i.id.clone())
            .collect();
        if req.drop_local && !deps.is_empty() {
            return Err(PropelError::InUse {
                kind: "snapshot".into(),
                id,
                dependents: deps,
            });
        }
        let snap = &mut s.snapshots[pos];
        // As the real one: a snapshot with neither a disk tier nor a remote one already (memory
        // only) has nothing to upload.
        if tiers_mut(snap).is_some_and(|t| {
            t.get("disk").is_none_or(Value::is_null) && t.get("remote").is_none_or(Value::is_null)
        }) {
            return Err(PropelError::InvalidArgument(format!(
                "snapshot {id} can't be pushed: it has no ready disk tier"
            )));
        }
        if let Some(t) = tiers_mut(snap) {
            t.insert("remote".into(), remote_tier(&id, false));
            if req.drop_local {
                t.insert("hot".into(), Value::Null);
                t.insert("disk".into(), Value::Null);
            }
        }
        if req.drop_local {
            snap.hot_state = Some("none".into());
        }
        Ok(snap.clone())
    }

    fn pull_snapshot(&self, req: PullRequest) -> Result<(Snapshot, bool)> {
        let mut s = self.enter(
            "pull_snapshot",
            format!(
                "pull_snapshot {} chunks={}{}",
                req.remote,
                req.chunks,
                if req.trust_publisher {
                    " trust_publisher"
                } else {
                    ""
                }
            ),
        )?;
        let r = crate::remote::pull::PullRef::parse(&req.remote)?;
        let public = matches!(r, crate::remote::pull::PullRef::Url(_));
        if let crate::remote::pull::PullRef::Url(url) = &r {
            let mut src = crate::remote::pull::public_source(url)?;
            src.trusted = req.trust_publisher;
            crate::remote::pull::check_trust(&src)?;
        }
        if s.remote_unset && !public {
            return Err(crate::daemon::remote::no_store("`snapshots pull` of an id"));
        }
        let id = r.id().to_owned();
        if let Some(pos) = s.snapshots.iter().position(|x| x.manifest["id"] == id.as_str()) {
            let snap = &mut s.snapshots[pos];
            if let Some(t) = tiers_mut(snap) {
                t.entry("remote").or_insert_with(|| remote_tier(&id, public));
            }
            return Ok((snap.clone(), false));
        }
        if id != SNAPSHOT_ID && !id.ends_with("RMT") {
            return Err(not_found("remote snapshot", &id));
        }
        let mut snap = snapshot();
        snap.manifest.insert("id".into(), Value::String(id.clone()));
        snap.manifest.insert("name".into(), Value::Null);
        if let Some(t) = tiers_mut(&mut snap) {
            t.insert("hot".into(), Value::Null);
            t.insert(
                "disk".into(),
                if req.chunks {
                    serde_json::json!({"state": "ready", "format": crate::chunks::FORMAT,
                        "page_bytes": crate::chunks::DEFAULT_PAGE_BYTES,
                        "compression": crate::chunks::COMPRESSION, "bytes": 381u64 << 20,
                        "index_sha256": "cd".repeat(32)})
                } else {
                    Value::Null
                },
            );
            t.insert("remote".into(), remote_tier(&id, public));
        }
        snap.hot_state = Some("none".into());
        s.snapshots.push(snap.clone());
        Ok((snap, true))
    }

    fn warm(&self, arg: &str) -> Result<Value> {
        let s = self.enter("warm", format!("warm {arg}"))?;
        if !s.snapshots.iter().any(|x| snapshot_matches(x, arg)) {
            return Err(not_found("snapshot", arg));
        }
        let r = crate::snapshots::WarmReport {
            id: SNAPSHOT_ID.into(),
            rehydrated: true,
            hot: crate::manifest::HotTier {
                kind: crate::manifest::HotKind::Hugetlbfs,
                path: format!("/run/propel/hugetlbfs/{SNAPSHOT_ID}.mem"),
                extra: Default::default(),
            },
            hot_reason: None,
            verified_chunks: 3,
            timings_ms: [("warm".to_owned(), 120.0)].into_iter().collect(),
        };
        serde_json::to_value(r).map_err(PropelError::internal)
    }

    fn cool(&self, arg: &str) -> Result<CoolResponse> {
        let mut s = self.enter("cool", format!("cool {arg}"))?;
        let m = s.snapshots.iter_mut().find(|x| snapshot_matches(x, arg));
        let m = m.ok_or_else(|| not_found("snapshot", arg))?;
        m.hot_state = Some("none".into());
        let id = m.manifest["id"].as_str().unwrap_or(arg).to_owned();
        Ok(CoolResponse {
            id,
            hot: CooledHot::Gone,
        })
    }

    fn spawn(&self, req: CreateInstanceRequest) -> Result<Vec<Instance>> {
        if self.state().spawn_blocks && client_goes() {
            self.state().spawn_cancelled = true;
            return Err(crate::boot::stopped("the spawn: its client went away"));
        }
        let mut s = self.enter("spawn", format!("spawn {} x{}", req.snapshot, req.count))?;
        s.last_spawn = Some(req.clone());
        if req.volume.is_some() && req.count != 1 {
            return Err(PropelError::InvalidArgument(
                "--volume attaches one instance: count must be 1".into(),
            ));
        }
        if req.wake.is_some() && req.volume.is_none() {
            return Err(PropelError::InvalidArgument("wake needs a volume".into()));
        }
        crate::instance::check_spawn(&req)?;
        if let Some(why) = req.wake.as_ref().and_then(WakePolicy::problem) {
            return Err(PropelError::InvalidArgument(why));
        }
        let found = s
            .snapshots
            .iter()
            .find(|x| snapshot_matches(x, &req.snapshot))
            .ok_or_else(|| not_found("snapshot", &req.snapshot))?;
        let field = |k: &str| found.manifest.get(k).and_then(Value::as_str).map(str::to_owned);
        let snap = field("id").ok_or_else(|| not_found("snapshot", &req.snapshot))?;
        let snap_name = field("name");
        // Past what a checkpoint's guest RAM serves, as the supervisor's spawns.
        let first_version = found
            .manifest
            .get(crate::checkpoint::LINEAGE)
            .and_then(|l| l.get("metadata_version"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let names: Vec<Option<String>> = if req.name.is_none() && req.auto_name {
            // Asleep and stopped instances keep their names, as on the daemon.
            let live = s
                .instances
                .iter()
                .chain(s.exited.iter().filter(|i| i.state.is_sleeping()))
                .filter_map(|i| i.name.as_deref());
            crate::instance::auto_names(snap_name.as_deref(), live, req.count)
                .into_iter()
                .map(Some)
                .collect()
        } else {
            (0..req.count)
                .map(|i| crate::instance::instance_name(req.name.as_deref(), i, req.count))
                .collect()
        };
        if let Some(taken) = s
            .instances
            .iter()
            .find(|i| i.name.is_some() && names.contains(&i.name))
            .map(|i| i.name.clone().unwrap_or_default())
        {
            if !req.replace {
                return Err(PropelError::NameConflict { name: taken });
            }
            s.instances.retain(|i| !names.contains(&i.name));
        }
        let free = s
            .capacity
            .saturating_sub(u32::try_from(s.instances.len()).unwrap_or(u32::MAX));
        if req.count > free {
            return Err(PropelError::CapacityExhausted {
                unit: "instances".into(),
                resource: "instances (--max-instances)".into(),
                need: u64::from(req.count),
                available: u64::from(free),
                retry_after_s: 1,
            });
        }
        let mut out = Vec::new();
        for name in names {
            let n = s.next;
            s.next += 1;
            let mut i = instance(n, name, &snap);
            i.owner.clone_from(&req.owner);
            i.snapshot_name.clone_from(&snap_name);
            if req.wait == WaitMode::None {
                i.state = InstanceState::Starting;
            }
            if req.clock_offset_ms != 0 || req.clock_from == ClockFrom::Snapshot {
                i.clock = Some(propel_proto::api::ClockInfo {
                    // A snapshot taken an hour ago.
                    offset_ms: match req.clock_from {
                        ClockFrom::Host => req.clock_offset_ms,
                        ClockFrom::Snapshot => -3_600_000,
                    },
                    from: req.clock_from,
                    target_ns: 0,
                    guest_wall_delta_ms: 0,
                    steps: 1,
                    rng_injected: 32,
                    first_delta_ms: None,
                    ur0: None,
                });
            }
            let meta = req.metadata.clone().unwrap_or_else(|| serde_json::json!({}));
            s.metadata.insert(i.id.clone(), (meta, first_version));
            if let Some(arg) = req.volume.as_deref() {
                let v = attach(&mut s, arg, &snap, &i.id)?;
                i.volume = Some(v.id);
                i.volume_name = v.name;
                i.wake = Some(propel_proto::api::InstanceWake {
                    policy: req.wake.clone().unwrap_or_default(),
                    ..Default::default()
                });
            }
            s.instances.push(i.clone());
            out.push(i);
        }
        Ok(out)
    }

    fn list_instances(&self, all: bool) -> Vec<Instance> {
        let mut s = self.state();
        s.calls.push(format!("list_instances all={all}"));
        let mut v = s.instances.clone();
        // Asleep and stopped instances are listed like live ones; crashed ones only with `all`.
        v.extend(s.exited.iter().filter(|i| all || i.state.is_sleeping()).cloned());
        v
    }

    fn get_instance(&self, arg: &str) -> Result<Instance> {
        let s = self.enter("get_instance", format!("get_instance {arg}"))?;
        let all: Vec<Instance> = s.instances.iter().chain(&s.exited).cloned().collect();
        find_instance(&all, arg)
            .cloned()
            .ok_or_else(|| not_found("instance", arg))
    }

    fn reset(&self, arg: &str, req: ResetRequest) -> Result<Instance> {
        if self.state().reset_blocks && client_goes() {
            self.state().reset_cancelled = true;
            return Err(crate::boot::stopped("the reset: its client went away"));
        }
        let mut s = self.enter("reset", {
            let into = req.snapshot.iter().map(|s| format!(" snapshot={s}"));
            let wait = req
                .wait_capacity_ms
                .iter()
                .map(|w| format!(" wait_capacity_ms={w}"));
            let more: String = into.chain(wait).collect();
            format!("reset {arg} timeout_ms={}{more}", req.timeout_ms)
        })?;
        let old = find_instance(&s.instances, arg)
            .cloned()
            .ok_or_else(|| not_found("instance", arg))?;
        if let Some(v) = &old.volume {
            return Err(crate::volume::reset_refused(
                &old.id,
                old.volume_name.as_deref().unwrap_or(v),
            ));
        }
        let (snap, snap_name) = match &req.snapshot {
            Some(arg) => {
                let found = s.snapshots.iter().find(|x| snapshot_matches(x, arg));
                let m = &found.ok_or_else(|| not_found("snapshot", arg))?.manifest;
                let field = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_owned);
                (field("id").unwrap_or_default(), field("name"))
            }
            None => (old.snapshot.clone(), old.snapshot_name.clone()),
        };
        let n = s.next;
        s.next += 1;
        let mut i = instance(n, old.name.clone(), &snap);
        i.snapshot_name = snap_name;
        i.owner.clone_from(&old.owner);
        // Same slot, same ports.
        i.slot = old.slot;
        i.ports = old.ports.clone();
        // Its metadata carries over, at the next version (as the supervisor's reset).
        if let Some((meta, version)) = s.metadata.remove(&old.id) {
            s.metadata.insert(i.id.clone(), (meta, version + 1));
        }
        s.instances.retain(|x| x.id != old.id);
        s.instances.push(i.clone());
        Ok(i)
    }

    fn checkpoint(&self, arg: &str, req: CheckpointRequest) -> Result<CheckpointResponse> {
        let mut s = self.enter(
            "checkpoint",
            format!("checkpoint {arg} name={:?} spawn={}", req.name, req.spawn),
        )?;
        s.last_checkpoint = Some(req.clone());
        crate::checkpoint::check_request(&req)?;
        let old = find_instance(&s.instances, arg)
            .filter(|i| i.state == InstanceState::Ready)
            .cloned()
            .ok_or_else(|| not_found("running instance", arg))?;
        if let Some(v) = &old.volume {
            return Err(crate::checkpoint::volume_refused(
                &old.id,
                old.volume_name.as_deref().unwrap_or(v),
            ));
        }
        let free = s
            .capacity
            .saturating_sub(u32::try_from(s.instances.len()).unwrap_or(u32::MAX));
        if req.spawn > free {
            return Err(PropelError::CapacityExhausted {
                unit: "instances".into(),
                resource: "instances (--max-instances)".into(),
                need: u64::from(req.spawn),
                available: u64::from(free),
                retry_after_s: 1,
            });
        }
        let parent = s
            .snapshots
            .iter()
            .find(|x| snapshot_matches(x, &old.snapshot))
            .cloned()
            .ok_or_else(|| not_found("snapshot", &old.snapshot))?;
        let parent_name = parent.manifest.get("name").and_then(Value::as_str);
        let name = req.name.clone().unwrap_or_else(|| {
            let taken: Vec<&str> = s
                .snapshots
                .iter()
                .filter_map(|x| x.manifest.get("name").and_then(Value::as_str))
                .collect();
            crate::checkpoint::auto_name(parent_name, taken)
        });
        let id = format!("snp_01JQ9C{:020}", s.snapshots.len());
        let (meta, version) = s
            .metadata
            .remove(&old.id)
            .unwrap_or_else(|| (serde_json::json!({}), 0));
        let mut snap = parent.clone();
        snap.manifest.insert("id".into(), Value::String(id.clone()));
        snap.manifest.insert("name".into(), Value::String(name.clone()));
        snap.manifest.insert(
            crate::checkpoint::LINEAGE.into(),
            serde_json::json!({"kind": "checkpoint", "parent_snapshot": old.snapshot, "instance": old.id,
                               "metadata_version": version}),
        );
        s.snapshots.push(snap.clone());
        let carry_on = req.restore_successor;
        // Nobody is sent to a successor that won't be there.
        let transferred = s.players.remove(&old.id).filter(|_| carry_on).unwrap_or(0);
        s.instances.retain(|x| x.id != old.id);
        let succ = carry_on.then(|| {
            let n = s.next;
            s.next += 1;
            let mut succ = instance(n, old.name.clone(), &id);
            succ.snapshot_name = Some(name.clone());
            succ.owner.clone_from(&old.owner);
            succ.slot = old.slot;
            succ.ports = old.ports.clone();
            succ.transferred = Some(transferred);
            s.metadata.insert(succ.id.clone(), (meta.clone(), version + 1));
            s.instances.push(succ.clone());
            succ
        });
        let live: Vec<String> = s.instances.iter().filter_map(|i| i.name.clone()).collect();
        let names = crate::instance::auto_names(Some(&name), live.iter().map(String::as_str), req.spawn);
        let mut forks = Vec::new();
        let fork_error = s.fork_error.clone().filter(|_| req.spawn > 0);
        for f in names.into_iter().filter(|_| fork_error.is_none()) {
            let n = s.next;
            s.next += 1;
            let mut i = instance(n, Some(f), &id);
            i.snapshot_name = Some(name.clone());
            // Past what the checkpoint's guest RAM serves (as the supervisor's forks).
            s.metadata.insert(i.id.clone(), (meta.clone(), version + 1));
            s.instances.push(i.clone());
            forks.push(i);
        }
        Ok(CheckpointResponse {
            snapshot: snap,
            instance: succ,
            forks,
            fork_error,
            transferred,
            timings_ms: CheckpointTimings {
                stage: Some(150.0),
                prep: req.prep.then_some(1200.0),
                drain: (transferred > 0).then_some(20.0),
                snapshot: Some(700.0),
                blink: Some(900.0),
                total: Some(1000.0),
                ..CheckpointTimings::default()
            },
            memory: Some(
                s.checkpoint_memory
                    .unwrap_or(propel_proto::api::CheckpointMemory {
                        hot: propel_proto::api::CheckpointHot::Fresh,
                        staging: propel_proto::api::DumpStaging::Ram,
                        changed_bytes: 1 << 30,
                    }),
            ),
        })
    }

    fn set_metadata(&self, arg: &str, metadata: Value) -> Result<MetadataVersion> {
        let mut s = self.enter("set_metadata", format!("set_metadata {arg} {metadata}"))?;
        crate::instance::check_metadata(&metadata)?;
        let id = match find_instance(&s.instances, arg) {
            Some(i) if i.state == InstanceState::Ready => i.id.clone(),
            found => {
                let i = found
                    .or_else(|| find_instance(&s.exited, arg))
                    .ok_or_else(|| not_found("instance", arg))?;
                return Err(PropelError::InUse {
                    kind: "instance".into(),
                    id: i.id.clone(),
                    dependents: vec![format!(
                        "it is {}: metadata reaches a ready instance's guest only",
                        i.state
                    )],
                });
            }
        };
        let version = s.metadata.get(&id).map_or(0, |m| m.1) + 1;
        s.metadata.insert(id, (metadata, version));
        Ok(MetadataVersion { version })
    }

    /// Every plugin loads: `<name>.jar` is the plugin `<name>`, version `1`.
    fn load_plugins(&self, arg: &str, req: LoadPluginsRequest) -> Result<LoadPluginsResponse> {
        let s = self.enter(
            "load_plugins",
            format!(
                "load_plugins {arg} plugins={} files={}",
                req.plugins.len(),
                req.files.len()
            ),
        )?;
        let wanted = crate::late_plugins::requested(&req)?;
        let i = find_instance(&s.instances, arg)
            .filter(|i| i.state == InstanceState::Ready)
            .ok_or_else(|| not_found("running instance", arg))?;
        if let Some(v) = &i.volume {
            let v = i.volume_name.as_deref().unwrap_or(v);
            return Err(crate::late_plugins::volume_refused(&i.id, v));
        }
        let mut files = Vec::new();
        for (dest, sha) in wanted {
            let blob = s
                .blobs
                .get(&sha)
                .ok_or_else(|| not_found("blob", &format!("sha256:{sha}")))?;
            files.push(plugins::PluginFile {
                dest,
                bytes: blob.len() as u64,
                sha256: sha.to_string(),
            });
        }
        if let Some(p) = plugins::request_problem(&files) {
            return Err(PropelError::InvalidArgument(p));
        }
        let loaded = |f: &plugins::PluginFile| plugins::LoadedPlugin {
            name: f.dest[plugins::DIR.len()..f.dest.len() - 4].to_owned(),
            version: "1".into(),
        };
        Ok(LoadPluginsResponse {
            loaded: files
                .iter()
                .filter(|f| plugins::is_jar(&f.dest))
                .map(loaded)
                .collect(),
            problems: Vec::new(),
            duration_ms: 1,
        })
    }

    fn exec(&self, arg: &str, kind: ExecKind) -> Result<Value> {
        let s = self.enter("exec", format!("exec {arg} {kind:?}"))?;
        find_instance(&s.instances, arg).ok_or_else(|| not_found("running instance", arg))?;
        Ok(match kind {
            ExecKind::Console { line, expect, .. } => {
                let lines = vec![format!("[00:00:04 INFO]: ran {line}")];
                if let Some(e) = expect
                    && !lines.iter().any(|l| l.contains(&e))
                {
                    return Err(PropelError::ExpectNotMatched { expect: e, lines });
                }
                serde_json::to_value(ExecResponse {
                    matched: true,
                    lines,
                    offset_from: 100,
                    offset_to: 140,
                })
                .expect("serialises")
            }
            ExecKind::Shell { argv, .. } => serde_json::to_value(ShellExecResponse {
                status: i32::from(argv.first().map(String::as_str) == Some("false")),
                stdout: format!("{}\n", argv.join(" ")),
                stderr: String::new(),
            })
            .expect("serialises"),
        })
    }

    fn logs(
        &self,
        arg: &str,
        from: Option<u64>,
        follow: bool,
        sink: &mut dyn FnMut(LogEvent) -> bool,
        wanted: &dyn Fn() -> bool,
    ) -> Result<()> {
        let lines = {
            let s = self.enter("logs", format!("logs {arg} from={from:?} follow={follow}"))?;
            find_instance(&s.instances, arg).ok_or_else(|| not_found("running instance", arg))?;
            s.log.clone()
        };
        let mut offset = 0u64;
        for text in lines {
            let next = offset + text.len() as u64 + 1;
            if offset >= from.unwrap_or(0) && !sink(LogEvent { offset, next, text }) {
                return Ok(());
            }
            offset = next;
        }
        // A follow ends when its client is gone, or the instance ended.
        while follow && wanted() && find_instance(&self.state().instances, arg).is_some() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }

    fn kill(&self, arg: &str, ignore_missing: bool, force: bool) -> Result<DeleteInstanceResponse> {
        let forced = if force { " --force" } else { "" };
        let mut s = self.enter("kill", format!("kill {arg}{forced}"))?;
        let all: Vec<Instance> = s.instances.iter().chain(&s.exited).cloned().collect();
        match find_instance(&all, arg) {
            Some(i) => {
                if let Some(e) = s.fail.get("kill_flush").filter(|_| i.volume.is_some() && !force) {
                    return Err(e.clone());
                }
                let id = i.id.clone();
                if let Some(slot) = i.slot {
                    self.groups().detach_slot(slot as u16);
                }
                s.instances.retain(|i| i.id != id);
                s.exited.retain(|i| i.id != id);
                // The volume stays: only `delete_volume` removes one.
                for v in s
                    .volumes
                    .iter_mut()
                    .filter(|v| v.instance.as_deref() == Some(&id))
                {
                    v.instance = None;
                    v.lease = None;
                }
                Ok(DeleteInstanceResponse {
                    id,
                    state: InstanceState::Gone,
                })
            }
            None if ignore_missing => Ok(DeleteInstanceResponse {
                id: arg.to_owned(),
                state: InstanceState::Gone,
            }),
            None => Err(not_found("instance", arg)),
        }
    }

    fn hibernate(
        &self,
        arg: &str,
        req: HibernateRequest,
        progress: &mut dyn FnMut(HibernatePhase, Option<String>),
    ) -> Result<Instance> {
        let push = if req.push { " push" } else { "" };
        let mut s = self.enter(
            "hibernate",
            format!("hibernate {arg} players={:?}{push}", req.players),
        )?;
        if req.push && s.remote_unset {
            return Err(crate::daemon::remote::no_store("`hibernate --push`"));
        }
        let Some(i) = find_instance(&s.instances, arg).cloned() else {
            // As the daemon: an asleep or stopped instance is there, just not ready.
            return match find_instance(&s.exited, arg) {
                Some(x) if x.state.is_sleeping() => Err(crate::volume::not_ready(&x.id, x.state)),
                _ => Err(not_found("instance", arg)),
            };
        };
        let Some(vol) = i.volume.clone() else {
            return Err(crate::volume::no_volume(&i.id));
        };
        if i.state != InstanceState::Ready {
            return Err(crate::volume::not_ready(&i.id, i.state));
        }
        let players = s.players.get(&i.id).copied().unwrap_or(0);
        if players > 0 && req.players == HibernatePlayers::Refuse {
            return Err(crate::volume::players_connected(&i.id, players));
        }
        for p in HibernatePhase::ALL {
            let skip =
                (p == HibernatePhase::Drain && players == 0) || (p == HibernatePhase::Push && !req.push);
            if !skip {
                progress(p, None);
            }
        }
        s.players.remove(&i.id);
        let n = s.next;
        s.next += 1;
        let snap = format!("snp_01JQA000000000000000000{n:03}");
        let v = find_volume(&mut s.volumes, &vol).ok_or_else(|| not_found("volume", &vol))?;
        v.lease = None;
        v.committed_snapshot = Some(snap.clone());
        let mut asleep = i.clone();
        asleep.state = InstanceState::Asleep;
        asleep.snapshot = snap;
        asleep.snapshot_name = None;
        asleep.pid = None;
        set_gateway(&mut asleep);
        asleep.ports.clear();
        asleep.timings_ms = Timings {
            flush: Some(40.0),
            snapshot: Some(300.0),
            compress: Some(900.0),
            hibernate: Some(1300.0),
            ..Timings::default()
        };
        s.instances.retain(|x| x.id != i.id);
        s.exited.push(asleep.clone());
        Ok(asleep)
    }

    fn wake(&self, arg: &str, req: WakeRequest) -> Result<Instance> {
        let mut s = self.enter(
            "wake",
            format!("wake {arg} clock_offset_ms={:?}", req.clock_offset_ms),
        )?;
        if let Some(live) = find_instance(&s.instances, arg).cloned() {
            if live.volume.is_none() {
                return Err(PropelError::InvalidArgument(format!(
                    "instance {} has no volume: it is never asleep",
                    live.id
                )));
            }
            // Already awake (or woken by a concurrent call): the same instance.
            return Ok(live);
        }
        let i = find_instance(&s.exited, arg)
            .cloned()
            .ok_or_else(|| not_found("instance", arg))?;
        if !i.state.is_sleeping() {
            return Err(PropelError::InvalidArgument(format!(
                "instance {} is {}, not asleep or stopped",
                i.id,
                serde_json::to_value(i.state)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            )));
        }
        let vol = i.volume.clone().ok_or_else(|| crate::volume::no_volume(&i.id))?;
        let v = find_volume(&mut s.volumes, &vol).ok_or_else(|| not_found("volume", &vol))?;
        v.generation += 1;
        v.lease = Some(VolumeLease {
            instance: i.id.clone(),
            since: now(),
        });
        let restore = i.state == InstanceState::Asleep && v.committed_snapshot.is_some();
        v.committed_snapshot = None;
        let cold_boot = match restore {
            true => s.cold_boot.clone(),
            false => Some("the instance stopped without a hibernate snapshot".into()),
        };
        let slot = i.slot.unwrap_or(0);
        let mut w = instance(slot + 1, i.name.clone(), &i.snapshot);
        w.id.clone_from(&i.id);
        w.snapshot_name.clone_from(&i.snapshot_name);
        w.owner.clone_from(&i.owner);
        w.volume = i.volume.clone();
        w.volume_name = i.volume_name.clone();
        w.wake = i.wake.clone().map(|mut x| {
            x.gateway = None;
            x
        });
        if cold_boot.is_some() {
            w.cold_boot_reason = cold_boot;
            w.timings_ms = Timings {
                api_to_ready: Some(20_000.0),
                ..Timings::default()
            };
        }
        s.wakes += 1;
        s.exited.retain(|x| x.id != i.id);
        s.instances.push(w.clone());
        Ok(w)
    }

    fn set_wake_policy(&self, arg: &str, policy: WakePolicy) -> Result<Instance> {
        let mut s = self.enter(
            "set_wake_policy",
            format!("set_wake_policy {arg} on_join={}", policy.on_join),
        )?;
        if let Some(why) = policy.problem() {
            return Err(PropelError::InvalidArgument(why));
        }
        // Found as `get_instance` finds it (a prefix: ≥ 8 characters, unambiguous).
        let all: Vec<Instance> = s.instances.iter().chain(&s.exited).cloned().collect();
        let id = find_instance(&all, arg)
            .map(|i| i.id.clone())
            .ok_or_else(|| not_found("instance", arg))?;
        let FakeState {
            instances, exited, ..
        } = &mut *s;
        let i = instances
            .iter_mut()
            .chain(exited.iter_mut())
            .find(|i| i.id == id)
            .expect("just found");
        if i.volume.is_none() {
            return Err(crate::volume::no_volume(&i.id));
        }
        let w = i.wake.get_or_insert_with(Default::default);
        w.policy = policy;
        if i.state.is_sleeping() {
            set_gateway(i);
        }
        Ok(i.clone())
    }

    fn create_volume(&self, req: CreateVolumeRequest) -> Result<Volume> {
        let mut s = self.enter("create_volume", format!("create_volume {}", req.from_snapshot))?;
        let snap = s
            .snapshots
            .iter()
            .find(|x| snapshot_matches(x, &req.from_snapshot))
            .and_then(|x| x.manifest.get("id").and_then(Value::as_str).map(str::to_owned))
            .ok_or_else(|| not_found("snapshot", &req.from_snapshot))?;
        if let Some(name) = &req.name {
            crate::volume::check_name(name)?;
            if s.volumes.iter().any(|v| v.name.as_ref() == Some(name)) {
                return Err(PropelError::NameConflict { name: name.clone() });
            }
        }
        let n = s.next_volume + 1;
        s.next_volume = n;
        let mut v = volume(n, req.name, &snap);
        if let Some(mib) = req.size_mib {
            v.bytes = mib << 20;
        }
        s.volumes.push(v.clone());
        Ok(v)
    }

    fn list_volumes(&self) -> Result<Vec<Volume>> {
        Ok(self.enter("list_volumes", "list_volumes".into())?.volumes.clone())
    }

    fn get_volume(&self, arg: &str) -> Result<Volume> {
        let mut s = self.enter("get_volume", format!("get_volume {arg}"))?;
        find_volume(&mut s.volumes, arg)
            .map(|v| v.clone())
            .ok_or_else(|| not_found("volume", arg))
    }

    fn delete_volume(&self, arg: &str, force: bool) -> Result<DeleteVolumeResponse> {
        let mut s = self.enter("delete_volume", format!("delete_volume {arg} force={force}"))?;
        let v = find_volume(&mut s.volumes, arg)
            .map(|v| v.clone())
            .ok_or_else(|| not_found("volume", arg))?;
        let users: Vec<String> = v.instance.iter().cloned().collect();
        if !users.is_empty() && !force {
            return Err(PropelError::InUse {
                kind: "volume".into(),
                id: v.id,
                dependents: users,
            });
        }
        s.instances.retain(|i| !users.contains(&i.id));
        s.exited.retain(|i| !users.contains(&i.id));
        s.volumes.retain(|x| x.id != v.id);
        Ok(DeleteVolumeResponse {
            id: v.id,
            instances_removed: users,
        })
    }

    fn create_network(&self, req: CreateNetworkRequest) -> Result<Network> {
        let s = self.enter("create_network", format!("create_network {}", req.name))?;
        // As the daemon: a member is running (any live state), or volume-backed and asleep or
        // stopped (its wake attaches it); the ready ones are attached in their slots.
        let live = s.instances.clone();
        let sleeping: Vec<Instance> = s
            .exited
            .iter()
            .filter(|i| i.state.is_sleeping() && i.volume.is_some())
            .cloned()
            .collect();
        drop(s);
        let g = self.groups();
        for i in live.iter().filter(|i| i.state == InstanceState::Ready) {
            if let Some(n) = i.slot {
                g.attach(&i.id, n as u16);
            }
        }
        g.create(&req, &|arg| {
            find_instance(&live, arg)
                .or_else(|| find_instance(&sleeping, arg))
                .map(|i| i.id.clone())
                .ok_or_else(|| not_found("running instance", arg))
        })
    }

    fn list_networks(&self) -> Result<Vec<Network>> {
        drop(self.enter("list_networks", "list_networks".into())?);
        Ok(self.groups().list())
    }

    fn get_network(&self, arg: &str) -> Result<Network> {
        drop(self.enter("get_network", format!("get_network {arg}"))?);
        self.groups().get(arg)
    }

    fn delete_network(&self, arg: &str) -> Result<Network> {
        drop(self.enter("delete_network", format!("delete_network {arg}"))?);
        self.groups().delete(arg)
    }

    fn busy(&self) -> bool {
        self.busy_in(&self.state())
    }

    fn shutdown(&self) {
        let panics = {
            let mut s = self.state();
            s.calls.push("shutdown".into());
            s.instances.clear();
            s.shutdown_panics
        };
        assert!(!panics, "the fake's shutdown panics");
    }
}
