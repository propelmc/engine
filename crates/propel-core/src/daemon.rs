//! `propel-engine serve` (spec §3.2, §5.2): the daemon. [`http`] maps the v1 API onto a
//! [`Backend`]; [`listen`] opens its listeners (the Unix socket, the token-authenticated localhost
//! TCP port, systemd socket activation) and runs it until SIGTERM/SIGINT or idle exit; [`gate`]
//! orders admissions FIFO; [`ending`] says what a stop leaves time for; [`bases`] says when the
//! bases of layered builds are made; [`keeper`] keeps the daemon's cache out of the host's way. The
//! backend — the supervisor that owns every instance — lives in `supervisor` (Linux and
//! macOS); [`fake`] is an in-memory backend for client tests.

#[cfg(unix)]
pub mod bases;
pub mod convert;
pub mod disk;
pub mod ending;
pub mod gate;
pub mod handoff;
pub mod http;
pub mod inflight;
pub mod keeper;
pub mod listen;
pub mod pool;
pub mod remote;
pub mod sweep;

#[cfg(any(test, feature = "testkit"))]
pub mod fake;

#[cfg(unix)]
pub mod supervisor;

use crate::Result;
use crate::digest::Sha256Hex;
use propel_proto::api::{
    BlobCreated, BuildPhase, CheckpointRequest, CheckpointResponse, CoolResponse, CreateInstanceRequest,
    CreateNetworkRequest, CreateSnapshotRequest, CreateVolumeRequest, DeleteInstanceResponse,
    DeleteVolumeResponse, ExecKind, Health, HibernatePhase, HibernateRequest, Instance, LoadPluginsRequest,
    LoadPluginsResponse, LogEvent, MetadataVersion, Network, PruneRequest, PruneResponse, PullRequest,
    PushRequest, ResetRequest, ResolvePluginsRequest, ResolvePluginsResponse, Snapshot, Volume, WakePolicy,
    WakeRequest,
};
use serde_json::Value;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// `Health.features` for a daemon on `backend`, sorted: everything this build offers there
/// ([`propel_proto::api::features`]). What only Firecracker offers is exactly what the
/// supervisor refuses on gVisor (`env_unsupported`): checkpoints (`snap`), `--clock-offset`,
/// `--clock-from snapshot`, plugins for a running server, remote tiers, and volumes with hibernate,
/// wake and wake-on-join.
pub fn features(backend: propel_proto::api::BackendId) -> Vec<String> {
    propel_proto::api::features::for_backend(backend)
}

/// A blob being read.
pub struct OpenBlob {
    /// Exactly what `data` yields.
    pub bytes: u64,
    pub data: Box<dyn Read + Send>,
}

impl std::fmt::Debug for OpenBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenBlob")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

/// What the API does, behind the HTTP layer. Every method blocks (the HTTP layer runs it on
/// tokio's blocking pool) and resolves instance and snapshot arguments itself: a full id, a
/// unique id prefix or a name (spec §5.1).
pub trait Backend: Send + Sync + 'static {
    /// `GET /v1/health`: cheap, never fails.
    fn health(&self) -> Health;

    /// `POST /v1/blobs`: stores `body`, which must hash to `sha256`.
    fn put_blob(&self, sha256: Sha256Hex, body: &mut dyn Read) -> Result<BlobCreated>;

    /// `GET` and `HEAD /v1/blobs/sha256:{hex}`: the blob opened for reading; `not_found` when it isn't there.
    fn open_blob(&self, sha256: &Sha256Hex) -> Result<OpenBlob>;

    /// `POST /v1/plugins/resolve`: remote plugins resolved as a build would, their jars in the
    /// store, in the request's order.
    fn resolve_plugins(&self, req: &ResolvePluginsRequest) -> Result<ResolvePluginsResponse>;

    /// `POST /v1/snapshots`: builds (or finds cached) the requested snapshot. `progress` gets each
    /// phase; `cancel` is set when the client goes away (every step checks it).
    fn build(
        &self,
        req: CreateSnapshotRequest,
        progress: &mut dyn FnMut(BuildPhase, String),
        cancel: Arc<AtomicBool>,
    ) -> Result<Snapshot>;

    /// `GET /v1/snapshots`: every snapshot, oldest first. One whose manifest can't be used is
    /// listed as `{"id":…,"state":"broken","error":…}`, never eligible.
    /// `bases`: those of layered builds too.
    fn list_snapshots(&self, bases: bool) -> Result<Vec<Snapshot>>;

    /// `GET /v1/snapshots/{id}`.
    fn get_snapshot(&self, arg: &str) -> Result<Snapshot>;

    /// `DELETE /v1/snapshots/{id}`: `in_use` while live instances restore from it, unless
    /// `force`, which kills them first.
    fn delete_snapshot(&self, arg: &str, force: bool) -> Result<PruneResponse>;

    /// `POST /v1/snapshots/{id}/push`: uploads the snapshot to the daemon's object store
    /// (manifest last) and records its remote tier; `drop_local` then drops its local memory.
    fn push_snapshot(&self, arg: &str, req: PushRequest) -> Result<Snapshot>;

    /// `POST /v1/snapshots/pull`: commits a remote snapshot locally (its remote tier only, or
    /// its chunks too); `true` when it was new here (201), `false` when it only gained a tier.
    fn pull_snapshot(&self, req: PullRequest) -> Result<(Snapshot, bool)>;

    /// `POST /v1/snapshots/prune`: the prune report.
    fn prune(&self, req: &PruneRequest) -> Result<Value>;

    /// `POST /v1/snapshots/{id}/warm`: the warm report.
    fn warm(&self, arg: &str) -> Result<Value>;

    /// `POST /v1/snapshots/{id}/cool`: its hot tier leaves RAM now, or once its disk tier is
    /// written; one in use stays.
    fn cool(&self, arg: &str) -> Result<CoolResponse>;

    /// `POST /v1/instances`: one instance per `count`, all or nothing.
    fn spawn(&self, req: CreateInstanceRequest) -> Result<Vec<Instance>>;

    /// `GET /v1/instances`: live instances, plus the last exited ones with `all`.
    fn list_instances(&self, all: bool) -> Vec<Instance>;

    /// `GET /v1/instances/{id}`.
    fn get_instance(&self, arg: &str) -> Result<Instance>;

    /// `POST /v1/instances/{id}/reset`: killed and restored from the same snapshot in the same
    /// slot (so the same host ports).
    fn reset(&self, arg: &str, req: ResetRequest) -> Result<Instance>;

    /// `POST /v1/instances/{id}/checkpoint` (`propel-engine snap`): a running instance without a
    /// volume snapshotted mid-game with its players held (zero-kick), a successor restored from the
    /// new snapshot in its slot, and `spawn` forks. A volume-backed one is `durable_ineligible`; a
    /// capacity shortfall is refused before any player is touched.
    fn checkpoint(&self, arg: &str, req: CheckpointRequest) -> Result<CheckpointResponse>;

    /// `PUT /v1/instances/{id}/metadata`: what the running guest's metadata service serves from
    /// now on (pushed over vsock, its long polls woken); the new version. `in_use` for an
    /// instance without a running VM, `invalid_argument` over 64 KiB.
    fn set_metadata(&self, arg: &str, metadata: Value) -> Result<MetadataVersion>;

    /// `POST /v1/instances/{id}/plugins`: plugins, their blobs uploaded before, loaded into a running
    /// instance without a volume. `invalid_argument` leaves it as it was; after a `plugin_load_failed`
    /// it takes no more plugins and no checkpoint.
    fn load_plugins(&self, arg: &str, req: LoadPluginsRequest) -> Result<LoadPluginsResponse>;

    /// `POST /v1/instances/{id}/exec`: an `ExecResponse` or a `ShellExecResponse`.
    fn exec(&self, arg: &str, kind: ExecKind) -> Result<Value>;

    /// `GET /v1/instances/{id}/logs`: the Paper log from `from` (default: the snapshot point),
    /// each line to `sink` until it returns `false`; with `follow`, until the instance ends or
    /// `wanted` (polled while the log is quiet) turns false.
    fn logs(
        &self,
        arg: &str,
        from: Option<u64>,
        follow: bool,
        sink: &mut dyn FnMut(LogEvent) -> bool,
        wanted: &dyn Fn() -> bool,
    ) -> Result<()>;

    /// `DELETE /v1/instances/{id}`: `not_found` unless `ignore_missing`. Kills the VM and
    /// forgets the instance; a volume it had stays (only [`Backend::delete_volume`] removes one).
    /// A volume-backed instance's world is saved first: a failed save is `flush_failed` and
    /// leaves it running, unless `force`.
    fn kill(&self, arg: &str, ignore_missing: bool, force: bool) -> Result<DeleteInstanceResponse>;

    /// `POST /v1/instances/{id}/hibernate`: flush, snapshot and stop a volume-backed instance
    /// (`asleep`). `progress` gets each phase. Refused while players are connected (unless
    /// `players: kick`) or without a volume (`durable_ineligible`); a failure before the commit
    /// leaves it `stopped`, one before the pause leaves it `ready`.
    fn hibernate(
        &self,
        arg: &str,
        req: HibernateRequest,
        progress: &mut dyn FnMut(HibernatePhase, Option<String>),
    ) -> Result<Instance>;

    /// `POST /v1/instances/{id}/wake`: an `asleep` or `stopped` instance restored from its
    /// committed snapshot, or cold-booted from its volume; concurrent wakes share one.
    fn wake(&self, arg: &str, req: WakeRequest) -> Result<Instance>;

    /// `PUT /v1/instances/{id}/wake`: a volume-backed instance's wake-on-join policy. An asleep
    /// instance's gateway takes it at once (`on_join: false` takes the gateway down and lets the
    /// slot go); a running one's when its VM next stops.
    fn set_wake_policy(&self, arg: &str, policy: WakePolicy) -> Result<Instance>;

    /// `POST /v1/volumes`.
    fn create_volume(&self, req: CreateVolumeRequest) -> Result<Volume>;

    /// `GET /v1/volumes`.
    fn list_volumes(&self) -> Result<Vec<Volume>>;

    /// `GET /v1/volumes/{id}`.
    fn get_volume(&self, arg: &str) -> Result<Volume>;

    /// `DELETE /v1/volumes/{id}`: `in_use` while attached to an instance, unless `force`, which
    /// kills (or forgets) that instance first. The only way a world is deleted.
    fn delete_volume(&self, arg: &str, force: bool) -> Result<DeleteVolumeResponse>;

    /// `POST /v1/networks`: a one-way network group over running instances (docs/api-v1.md#network-groups).
    fn create_network(&self, req: CreateNetworkRequest) -> Result<Network>;

    /// `GET /v1/networks`.
    fn list_networks(&self) -> Result<Vec<Network>>;

    /// `GET /v1/networks/{id}`.
    fn get_network(&self, arg: &str) -> Result<Network>;

    /// `DELETE /v1/networks/{id}`: its links come down; its members keep running.
    fn delete_network(&self, arg: &str) -> Result<Network>;

    /// Whether anything runs (instances, builds, background disk tiers) or would be forgotten (network
    /// groups): an idle-exit daemon stays up while it does ([`busy_with`]).
    fn busy(&self) -> bool;

    /// Stops everything the daemon runs (spec §3.2 SIGTERM): in-flight builds cancelled, every
    /// instance killed and reaped, the hot tiers a disk tier can re-warm dropped, the hugepage
    /// pool back to its baseline.
    fn shutdown(&self);
}

/// The one rule every [`Backend::busy`] applies: a live instance, a build in flight, a
/// background job (a disk tier still being written, a push still uploading or waiting to
/// retry) or a network group (the daemon's memory is all that has it) keeps an idle-exit daemon up.
/// Idle exit never cuts any of them short.
pub fn busy_with(live_instances: usize, builds: usize, background_jobs: u32, networks: bool) -> bool {
    live_instances > 0 || builds > 0 || background_jobs > 0 || networks
}

#[cfg(test)]
mod tests {
    use super::busy_with;

    #[test]
    fn instances_builds_pending_disk_tiers_and_networks_each_keep_the_daemon_busy() {
        assert!(!busy_with(0, 0, 0, false), "idle");
        assert!(busy_with(1, 0, 0, false), "an instance");
        assert!(busy_with(0, 1, 0, false), "a build");
        assert!(busy_with(0, 0, 1, false), "a background disk tier alone");
        assert!(
            busy_with(0, 0, 0, true),
            "a network whose members are gone or asleep"
        );
        assert!(busy_with(3, 2, 5, true));
    }

    /// Firecracker offers everything; gVisor all but what the supervisor refuses there.
    #[test]
    fn health_reports_the_backends_features() {
        use super::Backend;
        use propel_proto::api::BackendId;
        let fake = super::fake::FakeBackend::new();
        let fc = fake.health().features;
        assert_eq!(fc, super::features(BackendId::Firecracker));
        assert!(fc.is_sorted() && fc.iter().any(|f| f == "volumes"));
        fake.state().backend = BackendId::Gvisor;
        let gv = fake.health().features;
        assert_eq!(gv, propel_proto::api::features::ALL_BACKENDS);
        for f in [
            "instances.checkpoint",
            "instances.checkpoint_lean",
            "instances.clock_from",
            "instances.clock_offset",
            "snapshots.remote",
            "volumes",
        ] {
            assert!(fc.iter().any(|x| x == f) && !gv.iter().any(|x| x == f), "{f}");
        }
    }
}
