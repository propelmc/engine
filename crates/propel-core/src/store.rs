//! The on-disk layout of `$PROPEL_HOME` and the run dir (spec §2.1: `/run/propel`, on a Mac
//! `$PROPEL_HOME/run`), the content-addressed blob store, operation ids and the store lock.
//!
//! ```text
//! $PROPEL_HOME/images/sha256-<bake key>.ext4    0444 baked server layers (+ .json: bytes, sha256)
//!             images/base-<sha256>.ext4         the same for a base ([`Store::base_image`])
//!             images/.tmp-<op>.ext4             bake scratch
//!             blobs/sha256/<hex>                inputs: paper and plugin jars, files, world tars
//!             blobs/sha512/<hex>                the sha256 of the blob with this sha512 (an index)
//!             blobs/sha1/<hex>                  the same by sha1, the digest Mojang publishes
//!             blobs/servers/<key>               a pinned server build as first resolved and
//!                                               verified: its locked JSON ([`crate::resolve::known`])
//!             patched/sha256-<key>/              a Paperclip patched once (versions/, libraries/)
//!             patched/sha256-<key>.json          its record, written last ([`crate::paperclip`])
//!             worlds/sha256-<key>.tar            a cached base world (+ .json, written last)
//!             recipes/<recipe_hash>/{recipe.json,lock.json}
//!             layers/sha256-<key>.json          what is remembered of a server's plugins from build to
//!                                               build ([`crate::layers::Record`])
//!             layers/uses<version>-<jar's sha256>.json  whom the code of that plugin asks for
//!                                               ([`crate::jar::uses`])
//!             snapshots/<id>/{manifest.json,vmstate,boot.log,mem.chunks,mem.index.json,mem.first.json}
//!             snapshots/<id>/restored           empty: its mtime is when an instance restored
//!                                               from it last came up
//!             snapshots/<id>/built              empty: its mtime is when a build last answered with it
//!             snapshots/.staging/<op>/          a snapshot being committed
//!             snapshots/.staging/dump-<op>/{mem,vmstate}  snapshot/create target when RAM is short
//!             hot/<id>.mem                      hot tier on macOS: mapped from the disk
//!             verified/<sha256 of path>.json    images whose sha256 Propel checked, by stamp
//!             store.lock                        requests share it (waiting up to [`STORE_WAIT`]);
//!                                               removals, prune and warm take it alone
//!                                               ([`Store::lock_exclusive`])
//!             daemon.lock                       macOS: held by the home's one daemon
//!                                               ([`Store::try_claim`]), as the run dir's
//! /run/propel/shm/staging/<op>/{mem,vmstate}     snapshot/create target (tmpfs)
//!             dump/<op>/{mem,vmstate}           the same for a dump copied into hugetlbfs: its
//!                                               own tmpfs, `huge=always`, the mem preallocated
//!             shm/hot/<id>.mem                  hot tier (UFFD backing)
//!             hugetlbfs/<id>.mem                hot tier (hugetlb backing)
//!             hot.lock, hugepages.grown         the hot tier's host lock and pool record
//!             warm/<id>.lock                    preparing (warming, converting) a hot tier
//!             instances/<id>/                   one restored instance: spawn.json, state.json,
//!                                               holder.lock, reserved.json, sockets, logs
//!             daemon.lock                       held by the one daemon of the run dir, and on Linux
//!                                               of the host ([`Store::claim_host`])
//!             locks/bake-<key>.lock             one bake per bake key at a time
//!             locks/patch-<key>.lock            one patch of a Paperclip at a time
//!             locks/layers-<key>.lock           one writer of a server's record at a time
//!             propel.sock                       the daemon's socket
//!             start.lock                        held while a session daemon is started or replaced
//!             propel-serve.log{,.1}             a session daemon's log, and the one's before it
//!             vm-host                           macOS: the daemon's copy of the program its VMs run in
//! ```

mod claim;
pub(crate) mod data;

pub use crate::assets::download::Check;
use crate::assets::download::{VerifyError, copy_verified, sha256_file};
use crate::digest::{Digest, Sha256Hex, Sha512Hex};
use crate::fsx::{LockKind, RemoveOnDrop};
use crate::manifest::HotKind;
use crate::{PropelError, Result};
use sha2::{Digest as _, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use claim::{CLAIM_WAIT, Daemon, DaemonLock, Holder};
pub use data::{OLD_LOG, SESSION_LOG, START_LOCK};

/// The run directory of a Linux host's daemon, unless it was given another; the host's lock is in it.
pub const RUN_DIR: &str = "/run/propel";

/// How long a request waits for the store an `rm`, `prune` or `warm` holds alone
/// ([`Store::lock_shared`]): those are short, so a wait this long means one is stuck.
pub const STORE_WAIT: Duration = Duration::from_secs(30);

/// Where instance directories live under run dir `run` (the hugepage accounting reads them).
pub fn instances_dir(run: &Path) -> PathBuf {
    run.join("instances")
}

const HOT_LOCK: &str = "hot.lock";

/// The hot tier's host lock under run dir `run`: mounts, hot files, the 2 MiB pool and instance
/// admission all change under it.
pub fn hot_lock_path(run: &Path) -> PathBuf {
    run.join(HOT_LOCK)
}
pub const STAGING: &str = ".staging";
/// What a [`Store::disk_dump_staging`] directory's name starts with.
pub const DISK_DUMP_PREFIX: &str = "dump-";
pub const MANIFEST: &str = "manifest.json";
pub const VMSTATE: &str = "vmstate";
pub const BOOT_LOG: &str = "boot.log";
pub const MEM_CHUNKS: &str = "mem.chunks";
pub const MEM_INDEX: &str = "mem.index.json";
/// An empty file in a snapshot's dir whose mtime records its last restore
/// ([`crate::snapshots::mark_restored`]).
pub const RESTORED: &str = "restored";
/// Another one, for the last build that found the snapshot up to date
/// ([`crate::snapshots::mark_built`]).
pub const BUILT: &str = "built";
/// The staging memory file Firecracker writes.
pub const STAGING_MEM: &str = "mem";
pub const SNAPSHOT_ID_PREFIX: &str = "snp_";
/// A recipe record's canonical resolved recipe (`recipes/sha256-<hash>/recipe.json`).
pub const RECIPE_JSON: &str = "recipe.json";
/// A recipe record's lock (`recipes/sha256-<hash>/lock.json`).
pub const LOCK_JSON: &str = "lock.json";
pub const OP_ID_PREFIX: &str = "op_";
const IMAGE_TMP_PREFIX: &str = ".tmp-";
const BASE_IMAGE_PREFIX: &str = "base-";

/// `$PROPEL_HOME/store.lock` ([`Store::lock_file`]).
const STORE_LOCK: &str = "store.lock";

/// The longest path of a socket under run directory `run`: the one a server's guest is reached at.
#[cfg(unix)]
fn longest_socket(run: &Path) -> PathBuf {
    crate::instance::dir_of(run, &new_id("ins_")).join(propel_proto::guest::VSOCK_UDS)
}

/// Refuses a run directory so deep that the sockets in it couldn't be made: their paths have a limit
/// (103 bytes on macOS), and a server's would be the first to say so, after all of the setup.
#[cfg(unix)]
pub fn run_dir_fits(run: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: a sockaddr_un is plain bytes. One of them ends the path.
    let most = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path.len() - 1;
    let long = |p: &Path| p.as_os_str().as_bytes().len();
    let over = long(&longest_socket(run)).saturating_sub(most);
    if over == 0 {
        return Ok(());
    }
    Err(PropelError::EnvUnsupported {
        message: format!(
            "{} is too long a path for the sockets in it: at most {} bytes",
            run.display(),
            long(run).saturating_sub(over)
        ),
        remedy: Some("set PROPEL_RUN_DIR to a shorter one, for every command".into()),
    })
}

/// Where everything lives. `home` is `$PROPEL_HOME`; `run` is `/run/propel` (tmpfs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    pub home: PathBuf,
    pub run: PathBuf,
    /// The daemon's object store, as remote tiers record it (`https://host/bucket`): a remote
    /// tier there is readable here (eligibility rule 6).
    pub remote: Option<String>,
}

impl Store {
    pub fn new(home: &Path, run: &Path) -> Store {
        Store {
            home: home.to_path_buf(),
            run: run.to_path_buf(),
            remote: None,
        }
    }

    /// Creates the home and the run directory, if they aren't there: on macOS, where they are in a user's
    /// own home directory, for that user alone.
    pub fn make_dirs(&self) -> Result<()> {
        let make = |dir| {
            if cfg!(target_os = "macos") {
                crate::fsx::create_private_dir(dir)
            } else {
                std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))
            }
        };
        [&self.home, &self.run]
            .into_iter()
            .try_for_each(|dir| crate::fsx::past_an_uninstall(|| make(dir)))
    }

    /// This store with the daemon's object store (its [`crate::remote::RemoteConfig::store_id`]).
    pub fn with_remote(mut self, store_id: Option<String>) -> Store {
        self.remote = store_id;
        self
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.home.join("blobs/sha256")
    }
    pub fn blob(&self, sha: &Sha256Hex) -> PathBuf {
        self.blobs_dir().join(sha.to_string())
    }
    /// Blob `sha` opened for reading, and its size. Once open it stays readable, whatever removes
    /// it meanwhile.
    pub fn open_blob(&self, sha: &Sha256Hex) -> Result<(std::fs::File, u64)> {
        let path = self.blob(sha);
        let f = std::fs::File::open(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => PropelError::NotFound {
                kind: "blob".into(),
                id: format!("sha256:{sha}"),
            },
            _ => PropelError::io("open", &path, e),
        })?;
        let bytes = f.metadata().map_err(|e| PropelError::io("read", &path, e))?.len();
        Ok((f, bytes))
    }
    /// Marks blob `sha` as just asked for: its mtime is now, so a prune's grace
    /// ([`crate::snapshots::prune`]) spares it as long as a fresh upload. Best effort (logged):
    /// a blob that isn't there needs nothing. Unix only, where the daemon runs (Windows can't
    /// stamp a file opened read-only).
    pub fn renew_blob(&self, sha: &Sha256Hex) {
        if cfg!(windows) {
            return;
        }
        let path = self.blob(sha);
        let r = std::fs::File::open(&path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
        if let Err(e) = r
            && e.kind() != std::io::ErrorKind::NotFound
        {
            crate::logln!("propel: {} was not renewed: {e}", path.display());
        }
    }
    /// The index of blobs by sha512, the only digest Modrinth publishes: each file is named by a
    /// blob's sha512 and holds its sha256. Only a hint: an entry whose blob is gone counts for
    /// nothing.
    pub fn sha512_index_dir(&self) -> PathBuf {
        self.home.join("blobs/sha512")
    }
    pub fn sha512_index(&self, sha512: &Sha512Hex) -> PathBuf {
        self.sha512_index_dir().join(sha512.to_string())
    }
    /// The blob in the store whose content has this sha512, as recorded when it was ingested.
    pub fn lookup_sha512(&self, sha512: &Sha512Hex) -> Option<Sha256Hex> {
        self.lookup_index(&self.sha512_index(sha512))
    }
    /// Records that blob `sha256` has this sha512. Best effort: without it the blob is only
    /// downloaded again.
    pub fn record_sha512(&self, sha512: &Sha512Hex, sha256: &Sha256Hex) {
        Self::record_index(&self.sha512_index(sha512), sha256);
    }
    /// The same index by sha1, the digest Mojang publishes for its jars.
    pub fn sha1_index_dir(&self) -> PathBuf {
        self.home.join("blobs/sha1")
    }
    pub fn sha1_index(&self, sha1: &[u8; 20]) -> PathBuf {
        self.sha1_index_dir().join(hex::encode(sha1))
    }
    /// The blob in the store whose content has this sha1, as recorded when it was ingested.
    pub fn lookup_sha1(&self, sha1: &[u8; 20]) -> Option<Sha256Hex> {
        self.lookup_index(&self.sha1_index(sha1))
    }
    /// Records that blob `sha256` has this sha1 (best effort, as [`Store::record_sha512`]).
    pub fn record_sha1(&self, sha1: &[u8; 20], sha256: &Sha256Hex) {
        Self::record_index(&self.sha1_index(sha1), sha256);
    }
    /// The index of pinned server builds ([`crate::resolve::known`]).
    pub fn servers_index_dir(&self) -> PathBuf {
        self.home.join("blobs/servers")
    }
    /// Every index beside the blobs: their temp siblings are scratch, and an entry (a file named
    /// as one: a digest, a build's key) goes with the blob it names, or when it names none.
    pub fn index_dirs(&self) -> [PathBuf; 3] {
        [
            self.sha512_index_dir(),
            self.sha1_index_dir(),
            self.servers_index_dir(),
        ]
    }
    /// The sha256 a digest index entry at `path` names, if it is readable.
    pub fn index_entry(path: &Path) -> Option<Sha256Hex> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }
    /// [`Store::index_entry`], while that blob is in the store.
    fn lookup_index(&self, path: &Path) -> Option<Sha256Hex> {
        Self::index_entry(path).filter(|sha| self.blob(sha).is_file())
    }
    fn record_index(path: &Path, sha256: &Sha256Hex) {
        if let Err(e) = crate::fsx::write_atomic(path, sha256.to_string().as_bytes(), 0o644) {
            crate::logln!("propel: {} was not recorded: {e}", path.display());
        }
    }
    pub fn images_dir(&self) -> PathBuf {
        self.home.join("images")
    }
    /// A baked image, named by its bake key.
    pub fn image(&self, key: &Digest) -> PathBuf {
        self.images_dir().join(format!("{}.ext4", key.file_stem()))
    }
    /// The baked image's record (its bytes and sha256, so a build never rehashes it).
    pub fn image_meta(&self, key: &Digest) -> PathBuf {
        self.images_dir().join(format!("{}.json", key.file_stem()))
    }
    /// A base's server image, named by its content. Every snapshot has it that was made of the base, and brings it
    /// along to other stores: under a bake key it would be taken for theirs of that recipe. And it lacks the plugins
    /// that came late, of which Propel up to 0.3.1 knows nothing: that finds no image by such a name, and so makes no
    /// volume of it.
    pub fn base_image(&self, sha256: &Sha256Hex) -> PathBuf {
        self.images_dir()
            .join(format!("{BASE_IMAGE_PREFIX}{sha256}.ext4"))
    }
    pub fn image_tmp(&self, op: &str) -> PathBuf {
        self.images_dir().join(format!("{IMAGE_TMP_PREFIX}{op}.ext4"))
    }
    /// What an `images/` file ([`Store::image`], [`Store::image_meta`] or [`Store::base_image`]) is named by: its
    /// name without the extension.
    pub fn image_key(name: &str) -> Option<String> {
        let image = name.strip_suffix(".ext4");
        let stem = image.or_else(|| name.strip_suffix(".json"))?;
        let is_bases = || {
            let sha256 = image?.strip_prefix(BASE_IMAGE_PREFIX)?;
            sha256.parse::<Sha256Hex>().ok()
        };
        let is_one = Digest::from_file_stem(stem).is_some() || is_bases().is_some();
        is_one.then(|| stem.to_owned())
    }
    /// Whether that is a server image, and not what is remembered of one.
    pub fn is_image(name: &str) -> bool {
        name.ends_with(".ext4") && Store::image_key(name).is_some()
    }
    /// Whether an `images/` file is bake scratch ([`Store::image_tmp`]).
    pub fn is_image_tmp(name: &str) -> bool {
        name.starts_with(IMAGE_TMP_PREFIX)
    }
    /// The per-bake-key lock (on the run tmpfs): one bake of a key at a time.
    pub fn bake_lock(&self, key: &Digest) -> PathBuf {
        self.run.join("locks").join(format!("bake-{}.lock", key.hex()))
    }
    /// Patched Paperclips ([`crate::paperclip`]).
    pub fn patched_dir(&self) -> PathBuf {
        self.home.join("patched")
    }
    /// A patched Paperclip's tree, named by its [`crate::paperclip::key`].
    pub fn patched(&self, key: &Digest) -> PathBuf {
        self.patched_dir().join(key.file_stem())
    }
    /// Its record: present only once the tree is complete.
    pub fn patched_meta(&self, key: &Digest) -> PathBuf {
        self.patched_dir().join(format!("{}.json", key.file_stem()))
    }
    pub fn patched_tmp(&self, op: &str) -> PathBuf {
        self.patched_dir().join(format!("{IMAGE_TMP_PREFIX}{op}"))
    }
    /// One patch of a Paperclip at a time.
    pub fn patch_lock(&self, key: &Digest) -> PathBuf {
        self.run.join("locks").join(format!("patch-{}.lock", key.hex()))
    }
    /// Cached base worlds ([`crate::build::world`]).
    pub fn worlds_dir(&self) -> PathBuf {
        self.home.join("worlds")
    }
    /// A cached base world (a tar of the level directories), named by its world key.
    pub fn world(&self, key: &Digest) -> PathBuf {
        self.worlds_dir().join(format!("{}.tar", key.file_stem()))
    }
    /// Its record: present only once the tar is complete.
    pub fn world_meta(&self, key: &Digest) -> PathBuf {
        self.worlds_dir().join(format!("{}.json", key.file_stem()))
    }
    /// One writer or reader of a cached world at a time.
    pub fn world_lock(&self, key: &Digest) -> PathBuf {
        self.run.join("locks").join(format!("world-{}.lock", key.hex()))
    }
    /// What is remembered of a server that is built again and again ([`crate::layers::Record`]), by its
    /// [`crate::layers::server_key`].
    pub fn layers_dir(&self) -> PathBuf {
        self.home.join("layers")
    }
    pub fn layers_record(&self, key: &Digest) -> PathBuf {
        self.layers_dir().join(format!("{}.json", key.file_stem()))
    }
    /// What the code of a plugin's jar asks for ([`crate::jar::uses`]).
    pub fn jar_uses(&self, jar: &Sha256Hex) -> PathBuf {
        let version = crate::jar::uses::VERSION;
        self.layers_dir().join(format!("uses{version}-{jar}.json"))
    }
    /// One writer of a record at a time.
    pub fn layers_lock(&self, key: &Digest) -> PathBuf {
        self.run.join("locks").join(format!("layers-{}.lock", key.hex()))
    }
    pub fn world_tmp(&self, op: &str) -> PathBuf {
        self.worlds_dir().join(format!("{IMAGE_TMP_PREFIX}{op}.tar"))
    }
    /// The key a `patched/` or `worlds/` entry is named by (its tree, tar or record).
    pub fn cache_key(name: &str) -> Option<Digest> {
        let stem = name
            .strip_suffix(".tar")
            .or_else(|| name.strip_suffix(".json"))
            .unwrap_or(name);
        Digest::from_file_stem(stem)
    }
    pub fn recipes_dir(&self) -> PathBuf {
        self.home.join("recipes")
    }
    pub fn recipe_dir(&self, recipe_hash: &Digest) -> PathBuf {
        self.recipes_dir().join(recipe_hash.file_stem())
    }
    pub fn snapshots_dir(&self) -> PathBuf {
        self.home.join("snapshots")
    }
    pub fn snapshot_dir(&self, id: &str) -> PathBuf {
        self.snapshots_dir().join(id)
    }
    pub fn snapshot_staging(&self, op: &str) -> PathBuf {
        self.snapshots_dir().join(STAGING).join(op)
    }
    /// Where a memory dump goes when it is staged on the store's disk rather than in RAM
    /// ([`crate::staging`]): beside [`Store::snapshot_staging`] (one filesystem, so its
    /// vmstate is renamed into the commit), never the same directory, and swept with it.
    pub fn disk_dump_staging(&self, op: &str) -> PathBuf {
        self.snapshots_dir()
            .join(STAGING)
            .join(format!("{DISK_DUMP_PREFIX}{op}"))
    }
    pub fn shm(&self) -> PathBuf {
        self.run.join("shm")
    }
    pub fn shm_staging_dir(&self) -> PathBuf {
        self.shm().join("staging")
    }
    pub fn shm_staging(&self, op: &str) -> PathBuf {
        self.shm_staging_dir().join(op)
    }
    /// Memory dumps that are copied into a hugetlbfs hot tier (never renamed into tmpfs): a
    /// tmpfs of their own, `huge=always` where the kernel has it.
    pub fn dump_dir(&self) -> PathBuf {
        self.run.join("dump")
    }
    pub fn dump_staging(&self, op: &str) -> PathBuf {
        self.dump_dir().join(op)
    }
    /// Where a snapshot's memory is dumped before it becomes a hot tier of `kind`: one copied
    /// into hugetlbfs goes through [`Store::dump_staging`]; any other is renamed from where it is
    /// staged: a tmpfs one from [`Store::shm_staging`], one on disk from
    /// [`Store::disk_dump_staging`] (the same filesystem as its hot dir).
    pub fn mem_staging(&self, kind: &HotKind, op: &str) -> PathBuf {
        match kind {
            HotKind::Hugetlbfs => self.dump_staging(op),
            HotKind::Disk => self.disk_dump_staging(op),
            _ => self.shm_staging(op),
        }
    }
    /// The records of images whose content Propel verified ([`crate::snapshots::stamp`]).
    pub fn verified_dir(&self) -> PathBuf {
        self.home.join("verified")
    }
    pub fn shm_hot_dir(&self) -> PathBuf {
        self.shm().join("hot")
    }
    pub fn shm_hot(&self, id: &str) -> PathBuf {
        self.shm_hot_dir().join(format!("{id}.mem"))
    }
    pub fn hugetlbfs(&self) -> PathBuf {
        self.run.join("hugetlbfs")
    }
    pub fn hugetlb_hot(&self, id: &str) -> PathBuf {
        self.hugetlbfs().join(format!("{id}.mem"))
    }
    /// Hot files on disk ([`HotKind::Disk`]).
    pub fn disk_hot_dir(&self) -> PathBuf {
        self.home.join("hot")
    }
    /// The directory hot files of `kind` live in (an unknown kind: the tmpfs one).
    pub fn hot_dir(&self, kind: &HotKind) -> PathBuf {
        match kind {
            HotKind::Hugetlbfs => self.hugetlbfs(),
            HotKind::Disk => self.disk_hot_dir(),
            _ => self.shm_hot_dir(),
        }
    }
    /// Where snapshot `id`'s hot file of `kind` lives.
    pub fn hot_path(&self, kind: &HotKind, id: &str) -> PathBuf {
        self.hot_dir(kind).join(format!("{id}.mem"))
    }
    /// Whether `p` is a file directly in a hot-tier directory: the only hot paths Propel ever
    /// removes, whatever a manifest records.
    pub fn is_hot_path(&self, p: &Path) -> bool {
        p.parent()
            .is_some_and(|d| HotKind::ALL.iter().any(|k| d == self.hot_dir(k)))
    }
    pub fn instances(&self) -> PathBuf {
        instances_dir(&self.run)
    }
    pub fn hot_lock(&self) -> PathBuf {
        hot_lock_path(&self.run)
    }
    pub fn lock_file(&self) -> PathBuf {
        self.home.join(STORE_LOCK)
    }

    /// Shared hold on the store (a build, an upload, a spawn): any number at once, never
    /// alongside an exclusive one. A request waits up to [`STORE_WAIT`] for an exclusive holder
    /// (whose work is short) to finish, then is refused `in_use` (`kind: "store"`); a cancel or
    /// a shutdown ends the wait.
    pub fn lock_shared(&self) -> Result<StoreLock> {
        self.lock_within(LockKind::Shared, STORE_WAIT, || ())
    }

    /// One try for a shared hold: background work (the start's pre-warm, an eviction, the
    /// start's headroom) skips its turn rather than wait.
    pub fn try_lock_shared(&self) -> Result<StoreLock> {
        self.lock_within(LockKind::Shared, Duration::ZERO, || ())
    }

    /// Exclusive hold (a snapshot's or volume's removal, prune, warm): staging dirs are only
    /// removed while no build runs. One try, never waited for: holders of the shared lock (a
    /// build, a queued spawn) may keep it for minutes, and the caller has stopped the pre-warm,
    /// which shares it, and the disk tiers and pushes of what it removes, which a wait would
    /// let start again. A refused caller retries later.
    pub fn lock_exclusive(&self) -> Result<StoreLock> {
        self.lock_within(LockKind::Exclusive, Duration::ZERO, || ())
    }

    /// The store lock as `how`, retried every [`crate::fsx::LOCK_POLL`] for at most `patience`
    /// (one try when zero) unless a cancel or a shutdown ends the wait
    /// ([`crate::boot::stop_checkpoint`]); `on_wait` is called once, when the first try failed
    /// and it waits.
    pub fn lock_within(
        &self,
        how: LockKind,
        patience: Duration,
        on_wait: impl FnOnce(),
    ) -> Result<StoreLock> {
        let path = self.lock_file();
        let open = || {
            crate::fsx::open_lock_file(&path).map_err(|e| match e.kind() {
                std::io::ErrorKind::PermissionDenied => PropelError::EnvUnsupported {
                    message: format!("the store {} belongs to root", self.home.display()),
                    remedy: Some("re-run the command with `sudo`".into()),
                },
                _ => PropelError::io("open", &path, e),
            })
        };
        let until = Instant::now() + patience;
        let mut on_wait = Some(on_wait);
        loop {
            if let Some(held) =
                crate::fsx::try_lock(open()?, how).map_err(|e| PropelError::io("lock", &path, e))?
            {
                return Ok(StoreLock { _held: held });
            }
            if Instant::now() >= until {
                return Err(PropelError::InUse {
                    kind: "store".into(),
                    id: self.home.display().to_string(),
                    dependents: vec![format!("{} (retry once it ends)", holders_of(other(how)))],
                });
            }
            crate::boot::stop_checkpoint("while waiting for the snapshot store")?;
            if let Some(f) = on_wait.take() {
                f();
            }
            std::thread::sleep(crate::fsx::LOCK_POLL.min(until.saturating_duration_since(Instant::now())));
        }
    }

    /// Stores what `fill` writes as a blob, hashing it as it is written (one pass, no re-read).
    /// An existing blob of the same digest is kept.
    pub fn put_blob_with(&self, fill: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<Sha256Hex> {
        let dir = self.blobs_dir();
        std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
        let tmp = crate::fsx::temp_sibling(&dir.join("blob"));
        let guard = RemoveOnDrop::new(&tmp);
        let f = std::fs::File::create(&tmp).map_err(|e| PropelError::io("write", &tmp, e))?;
        let mut w = Hashing {
            inner: std::io::BufWriter::with_capacity(1 << 20, f),
            sha: Sha256::new(),
        };
        fill(&mut w)?;
        w.inner.flush().map_err(|e| PropelError::io("write", &tmp, e))?;
        let sha = Sha256Hex(w.sha.finalize().into());
        let dst = self.blob(&sha);
        if !dst.is_file() {
            crate::fsx::publish(&tmp, &dst, 0o444)?;
            guard.disarm();
        }
        Ok(sha)
    }

    /// Stores a local file as a blob; returns its digest and size. An existing blob of the same
    /// digest is kept (its name is its content), so the common case only reads the source.
    pub fn put_blob_file(&self, src: &Path) -> Result<(Sha256Hex, u64)> {
        let sha = sha256_file(src).map_err(|e| PropelError::io("read", src, e))?;
        if let Ok(md) = std::fs::metadata(self.blob(&sha)) {
            return Ok((sha, md.len()));
        }
        let f = std::fs::File::open(src).map_err(|e| PropelError::io("read", src, e))?;
        let want = Check {
            sha256: Some(sha),
            ..Check::default()
        };
        self.ingest(f, &want).map_err(|e| match e {
            VerifyError::Read(e) => PropelError::io("read", src, e),
            VerifyError::Mismatch(m) => {
                PropelError::Internal(format!("{}: changed while read ({m})", src.display()))
            }
            VerifyError::Local(e) => e,
        })
    }

    /// Streams `body` into the blob store through [`copy_verified`]: every expectation in `want`
    /// is checked before the blob is published, and a partial file never survives a failure. A
    /// blob checked against a sha512 or a sha1 is found by it from then on
    /// ([`Store::lookup_sha512`], [`Store::lookup_sha1`]).
    pub fn ingest(&self, body: impl Read, want: &Check) -> Result<(Sha256Hex, u64), VerifyError> {
        let dir = self.blobs_dir();
        let local = |what: &str, p: &Path, e: std::io::Error| VerifyError::Local(PropelError::io(what, p, e));
        std::fs::create_dir_all(&dir).map_err(|e| local("create", &dir, e))?;
        let tmp = crate::fsx::temp_sibling(&dir.join("blob"));
        let guard = RemoveOnDrop::new(&tmp);
        let mut f = std::fs::File::create(&tmp).map_err(|e| local("write", &tmp, e))?;
        let (sha256, total) = copy_verified(body, &mut f, want, &|e| local("write", &tmp, e))?;
        drop(f);
        crate::fsx::publish(&tmp, &self.blob(&sha256), 0o444).map_err(VerifyError::Local)?;
        guard.disarm();
        if let Some(sha512) = &want.sha512 {
            self.record_sha512(sha512, &sha256);
        }
        if let Some(sha1) = &want.sha1 {
            self.record_sha1(sha1, &sha256);
        }
        Ok((sha256, total))
    }
}

/// A writer that hashes what passes through.
struct Hashing<W> {
    inner: W,
    sha: Sha256,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.sha.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Who holds a `how` hold on the store, in API terms (a refusal names them, a waiting build
/// says it waits for them).
pub fn holders_of(how: LockKind) -> &'static str {
    match how {
        LockKind::Exclusive => "a snapshot or volume removal, prune or warm",
        LockKind::Shared => {
            "a build, blob upload or read, plugin resolve, restore, checkpoint, hibernate or transfer in progress"
        }
    }
}

fn other(how: LockKind) -> LockKind {
    match how {
        LockKind::Shared => LockKind::Exclusive,
        LockKind::Exclusive => LockKind::Shared,
    }
}

/// A held `store.lock`; released on drop.
#[derive(Debug)]
pub struct StoreLock {
    _held: crate::fsx::FileLock,
}

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `N` (≤ 256) random bytes from the kernel. On Windows (the client, which mints no ids or tokens
/// a daemon trusts) they are SipHash outputs of a counter under std's per-process random keys,
/// which std seeds from the system RNG (`ProcessPrng`).
#[cfg(windows)]
pub fn random_bytes<const N: usize>() -> [u8; N] {
    use std::hash::{BuildHasher, Hasher};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let keys = std::hash::RandomState::new();
    let mut b = [0u8; N];
    for chunk in b.chunks_mut(8) {
        let mut h = keys.build_hasher();
        h.write_u64(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
    }
    b
}

/// `N` (≤ 256) random bytes from the kernel.
#[cfg(unix)]
pub fn random_bytes<const N: usize>() -> [u8; N] {
    const { assert!(N <= 256, "getentropy fills at most 256 bytes") };
    let mut b = [0u8; N];
    // SAFETY: fills our own buffer of N ≤ 256 bytes (getrandom never returns short for ≤ 256).
    #[cfg(target_os = "linux")]
    let ok = unsafe { libc::getrandom(b.as_mut_ptr().cast(), N, 0) } == N as isize;
    // SAFETY: as above.
    #[cfg(not(target_os = "linux"))]
    let ok = unsafe { libc::getentropy(b.as_mut_ptr().cast(), N) } == 0;
    assert!(ok, "the kernel's RNG failed: {}", std::io::Error::last_os_error());
    b
}

/// A ULID (Crockford base32: 48-bit millisecond time, then 80 random bits) — sortable by time.
pub fn ulid_at(ms: u64, rand: [u8; 10]) -> String {
    let mut v: u128 = u128::from(ms & ((1 << 48) - 1)) << 80;
    for (i, b) in rand.iter().enumerate() {
        v |= u128::from(*b) << (8 * (9 - i));
    }
    (0..26)
        .rev()
        .map(|i| CROCKFORD[((v >> (5 * i)) & 31) as usize] as char)
        .collect()
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A new snapshot id: `snp_<ULID>`.
pub fn snapshot_id() -> String {
    new_id(SNAPSHOT_ID_PREFIX)
}

/// A new operation id (staging names): `op_<ULID>`.
pub fn op_id() -> String {
    new_id(OP_ID_PREFIX)
}

/// A new `<prefix><ULID>` id.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}{}", ulid_at(now_ms(), random_bytes()))
}

/// Whether `s` is a `<prefix><ULID>` id.
pub fn is_id(prefix: &str, s: &str) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|u| u.len() == 26 && u.bytes().all(|b| CROCKFORD.contains(&b)))
}

/// The items whose `<prefix><ULID>` id starts with `arg`, when `arg` is an id prefix (`prefix`
/// plus at least 4 ULID characters, any case); `None` when it isn't one.
pub fn by_id_prefix<'a, T>(
    items: &'a [T],
    id: impl Fn(&T) -> &str,
    prefix: &str,
    arg: &str,
) -> Option<Vec<&'a T>> {
    let upper = arg.to_ascii_uppercase();
    let want = upper
        .strip_prefix(&prefix.to_ascii_uppercase())
        .filter(|p| p.len() >= 4)?;
    Some(
        items
            .iter()
            .filter(|t| id(t).get(prefix.len()..).is_some_and(|u| u.starts_with(want)))
            .collect(),
    )
}

/// The ULID of an operation id (VM ids are built from it).
pub fn op_suffix(op: &str) -> &str {
    op.strip_prefix(OP_ID_PREFIX).unwrap_or(op)
}

/// Whether `s` is a snapshot id this build makes (and so a safe path segment).
pub fn is_snapshot_id(s: &str) -> bool {
    is_id(SNAPSHOT_ID_PREFIX, s)
}

#[cfg(test)]
mod tests;
