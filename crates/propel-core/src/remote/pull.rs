//! `snapshots pull` (spec §3.2): a remote snapshot committed locally with `tiers.remote` only.
//!
//! A pull downloads the manifest, `vmstate`, `mem.index.json`, and `boot.log` and `mem.first.json`
//! if they are there (kilobytes to a few MiB), never `mem.chunks` — a restore pages that in
//! lazily — unless `chunks` asks for the whole image (download-then-restore: the chunks become a
//! ready disk tier). Everything is checked before the commit: the manifest's fingerprint hash, the
//! vmstate's sha256 and size, the index against the remote tier's `index_sha256`, and the chunks
//! against `chunks_sha256` and every frame against the index. The two optional files have no
//! checksum: whoever reads them expects anything in them. A layered snapshot's server image
//! ([`super::image_of`]) comes along, checked against the manifest and so against its name, unless
//! this store has it: no build ever takes it for one of its own. The commit is the local rule: a
//! staging dir renamed into place, the manifest written last. A snapshot that is here already gets
//! what it lacks of all this.

use super::chunks::{FetchPolicy, with_retries};
use super::{ObjectStore, RemoteConfig, SMALL_OBJECT_LIMIT, StoreError, list_snapshots};
use crate::assets::download::sha256_file;
use crate::chunks::{ChunkIndex, ChunkReader};
use crate::digest::Sha256Hex;
use crate::fsx::RemoveOnDrop;
use crate::manifest::{DiskTier, DiskTierState, ImageRef, Manifest, RemoteTier};
use crate::snapshots;
use crate::store::{self, Store};
use crate::{PropelError, Result};
use serde_json::Map;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Where a pulled snapshot lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The store's identity ([`RemoteConfig::store_id`]), as the local remote tier records it.
    pub store: String,
    /// The snapshot's key prefix (no trailing `/`).
    pub prefix: String,
    /// Read without credentials (a plain URL).
    pub public: bool,
    /// The operator vouches for a public source's publisher (`--trust-publisher`): only then is
    /// it pulled, since its `vmstate` is restored as root.
    pub trusted: bool,
}

/// What `snapshots pull` was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullRef {
    /// `snp_…`: found by listing the daemon's store.
    Id(String),
    /// `<fingerprint dir>/snp_…` under the daemon's store's `snapshots/`.
    Rel(String),
    /// `http(s)://…/snapshots/<fingerprint dir>/snp_…[/]`: a public snapshot directory.
    Url(String),
}

impl PullRef {
    pub fn parse(arg: &str) -> Result<PullRef> {
        if arg.starts_with("http://") || arg.starts_with("https://") {
            return Ok(PullRef::Url(arg.trim_end_matches('/').to_owned()));
        }
        if store::is_snapshot_id(arg) {
            return Ok(PullRef::Id(arg.to_owned()));
        }
        match arg.trim_matches('/').split_once('/') {
            Some((fp, id)) if valid_fp_dir(fp) && store::is_snapshot_id(id) => {
                Ok(PullRef::Rel(format!("{fp}/{id}")))
            }
            _ => Err(PropelError::InvalidArgument(format!(
                "{arg:?} is not a snapshot id, a `<fingerprint>/<id>` key or an http(s) URL"
            ))),
        }
    }

    /// The snapshot id it names.
    pub fn id(&self) -> &str {
        match self {
            PullRef::Id(id) => id,
            PullRef::Rel(r) | PullRef::Url(r) => r.rsplit('/').next().unwrap_or(r),
        }
    }
}

/// `sha256-<64 hex>`: a fingerprint dir as push writes it.
fn valid_fp_dir(s: &str) -> bool {
    s.strip_prefix("sha256-")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// Finds `r` (an id or a key) in the daemon's store.
pub fn locate(cfg: &RemoteConfig, os: &dyn ObjectStore, r: &PullRef) -> Result<Source> {
    let prefix = match r {
        PullRef::Url(_) => {
            return Err(PropelError::Internal(
                "a URL is pulled through its own store".into(),
            ));
        }
        PullRef::Rel(rel) => cfg.key(&format!("{}/{rel}", super::SNAPSHOTS)),
        PullRef::Id(id) => {
            let found: Vec<_> = list_snapshots(cfg, os)
                .map_err(|e| e.store_failed("listing the remote snapshots"))?
                .into_iter()
                .filter(|l| &l.id == id && l.has(store::MANIFEST))
                .collect();
            match found.as_slice() {
                [one] => one.prefix.clone(),
                [] => {
                    return Err(PropelError::NotFound {
                        kind: "remote snapshot".into(),
                        id: id.clone(),
                    });
                }
                many => {
                    return Err(PropelError::InvalidArgument(format!(
                        "remote snapshot {id} is under {} fingerprints ({}): pull `<fingerprint>/{id}`",
                        many.len(),
                        many.iter().map(|l| l.rel.as_str()).collect::<Vec<_>>().join(", ")
                    )));
                }
            }
        }
    };
    Ok(Source {
        store: cfg.store_id(),
        prefix,
        public: false,
        trusted: false,
    })
}

/// A public snapshot directory's source: the URL's endpoint, its path the prefix.
pub fn public_source(url: &str) -> Result<Source> {
    let cfg = RemoteConfig::public(url)?;
    let id = url.rsplit('/').next().unwrap_or_default();
    if !store::is_snapshot_id(id) {
        return Err(PropelError::InvalidArgument(format!(
            "{url:?} does not end in a snapshot id (…/snapshots/<fingerprint>/snp_…)"
        )));
    }
    Ok(Source {
        store: cfg.endpoint,
        prefix: cfg.prefix,
        public: true,
        trusted: false,
    })
}

/// What a pull did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PullReport {
    /// Objects downloaded (names under the prefix).
    pub downloaded: Vec<String>,
    pub bytes: u64,
    /// The snapshot was here already (its remote tier recorded, and its chunks if asked for).
    pub already: bool,
    pub ms: f64,
}

fn fetch_err(e: StoreError, what: &str) -> PropelError {
    // A pull fetches before anything starts: the store's failure is the fetch's.
    PropelError::RemoteFetchFailed {
        message: format!("{what}: {e}"),
        chunk: None,
    }
}

fn mismatch(src: &Source, what: &str, why: String) -> PropelError {
    PropelError::RemoteFetchFailed {
        message: format!("{}/{what}: {why}", src.prefix),
        chunk: None,
    }
}

/// The remote snapshot's manifest, checked: its fingerprint hash, the id its key names and a
/// ready remote tier.
pub fn fetch_manifest(os: &dyn ObjectStore, src: &Source, id: &str) -> Result<(Manifest, RemoteTier)> {
    let key = format!("{}/{}", src.prefix, store::MANIFEST);
    let raw = os.get(&key).map_err(|e| fetch_err(e, "the remote manifest"))?;
    let m = Manifest::from_json(&raw)?;
    if m.id != id {
        return Err(mismatch(
            src,
            store::MANIFEST,
            format!("records the id {:?}", m.id),
        ));
    }
    if crate::layers::is_base(&m) {
        let why = super::IS_A_BASE;
        return Err(PropelError::InvalidArgument(format!(
            "snapshot {id} can't be pulled: {why}"
        )));
    }
    let tier = crate::eligibility::remote_ready(&m)
        .cloned()
        .ok_or_else(|| mismatch(src, store::MANIFEST, "has no ready remote tier".into()))?;
    if tier.format != crate::chunks::FORMAT || tier.compression != crate::chunks::COMPRESSION {
        return Err(PropelError::UnsupportedSnapshot {
            id: m.id.clone(),
            reasons: vec![propel_proto::api::IneligibleReason {
                field: "artifacts.mem.tiers.remote.format".into(),
                kind: propel_proto::api::IneligibleKind::Unsupported,
                snapshot: Some(format!("{}+{}", tier.format, tier.compression).into()),
                host: Some(format!("{}+{}", crate::chunks::FORMAT, crate::chunks::COMPRESSION).into()),
            }],
        });
    }
    Ok((m, tier))
}

/// A writer that refuses to grow past `left` bytes: a store (or a public URL) that serves more
/// than the manifest says never fills the disk.
struct Limited<W> {
    inner: W,
    left: u64,
}

impl<W: Write> Write for Limited<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() as u64 > self.left {
            return Err(std::io::Error::other("more bytes than the manifest says"));
        }
        let n = self.inner.write(buf)?;
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Downloads `name` into `dir` (streamed, at most `limit` bytes); its sha256 and length.
fn download(
    os: &dyn ObjectStore,
    src: &Source,
    dir: &Path,
    name: &str,
    limit: u64,
    report: &mut PullReport,
) -> std::result::Result<(Sha256Hex, u64), PropelError> {
    let path = dir.join(name);
    let f = std::fs::File::create(&path).map_err(|e| PropelError::io("create", &path, e))?;
    let mut f = Limited {
        inner: f,
        left: limit,
    };
    let n = os
        .get_to(&format!("{}/{name}", src.prefix), &mut f)
        .map_err(|e| fetch_err(e, name))?;
    f.flush().map_err(|e| PropelError::io("write", &path, e))?;
    drop(f);
    let sha = sha256_file(&path).map_err(|e| PropelError::io("read", &path, e))?;
    report.downloaded.push(name.to_owned());
    report.bytes += n;
    Ok((sha, n))
}

/// Downloads `name`, one of [`super::OPTIONAL`], into `dir` if it is there. If it can't be had the snapshot
/// goes without it, and the log says so.
fn download_optional(
    os: &dyn ObjectStore,
    src: &Source,
    dir: &Path,
    name: &str,
    limit: u64,
    report: &mut PullReport,
) {
    let key = format!("{}/{name}", src.prefix);
    let twice = FetchPolicy {
        attempts: 2,
        ..FetchPolicy::default()
    };
    let path = dir.join(name);
    let saved = match with_retries(&twice, || os.get(&key)) {
        Err(StoreError::NotFound(_)) => return,
        Err(e) => Err(e.to_string()),
        Ok(b) if b.len() as u64 > limit => Err(format!("{key}: {} bytes, more than {limit}", b.len())),
        Ok(b) => std::fs::write(&path, &b)
            .map(|()| b.len() as u64)
            .map_err(|e| format!("write {}: {e}", path.display())),
    };
    match saved {
        Ok(n) => {
            report.downloaded.push(name.to_owned());
            report.bytes += n;
        }
        Err(why) => {
            crate::logln!("snapshots pull: without {name}: {why}");
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The index at `path`, checked against `tier` and the snapshot's memory size.
pub fn read_index(path: &Path, tier: &RemoteTier, mem_bytes: u64) -> std::result::Result<ChunkIndex, String> {
    let raw = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let sha = Sha256Hex::of(&raw);
    if sha != tier.index_sha256 {
        return Err(format!(
            "{} has sha256 {sha}; the manifest pins {}",
            store::MEM_INDEX,
            tier.index_sha256
        ));
    }
    let index = ChunkIndex::from_json(&raw).map_err(|e| e.to_string())?;
    if index.total_bytes != mem_bytes || index.page_bytes != tier.page_bytes {
        return Err(format!(
            "{} describes {} bytes in {}-byte pages; the snapshot's memory is {mem_bytes} in {}",
            store::MEM_INDEX,
            index.total_bytes,
            index.page_bytes,
            tier.page_bytes
        ));
    }
    Ok(index)
}

/// Downloads `mem.chunks` into `dir` and checks it whole and frame by frame; the disk tier it
/// makes.
fn download_chunks(
    os: &dyn ObjectStore,
    src: &Source,
    dir: &Path,
    tier: &RemoteTier,
    index: ChunkIndex,
    report: &mut PullReport,
) -> Result<DiskTier> {
    let (sha, n) = download(os, src, dir, store::MEM_CHUNKS, tier.bytes, report)?;
    if sha != tier.chunks_sha256 || n != tier.bytes {
        return Err(mismatch(
            src,
            store::MEM_CHUNKS,
            format!(
                "{n} bytes with sha256 {sha}; the manifest says {} with {}",
                tier.bytes, tier.chunks_sha256
            ),
        ));
    }
    let path = dir.join(store::MEM_CHUNKS);
    let f = std::fs::File::open(&path).map_err(|e| PropelError::io("open", &path, e))?;
    ChunkReader::new(index, std::io::BufReader::new(f))
        .and_then(|mut r| r.verify_frames())
        .map_err(|e| mismatch(src, store::MEM_CHUNKS, e.to_string()))?;
    Ok(DiskTier {
        state: DiskTierState::Ready,
        format: tier.format.clone(),
        page_bytes: tier.page_bytes,
        compression: tier.compression.clone(),
        bytes: tier.bytes,
        index_sha256: tier.index_sha256,
        extra: Map::new(),
    })
}

/// The server image that goes with `m` ([`super::image_of`]) and where it belongs, if it isn't there.
fn missing_image<'a>(store: &Store, m: &'a Manifest) -> Option<(&'a ImageRef, PathBuf)> {
    let image = super::image_of(m)?;
    let path = store.image(&Store::content_key(&image.sha256));
    (!path.exists()).then_some((image, path))
}

/// Brings the [`missing_image`] by way of `dir`.
fn fetch_image(
    store: &Store,
    os: &dyn ObjectStore,
    src: &Source,
    dir: &Path,
    m: &Manifest,
    report: &mut PullReport,
) -> Result<()> {
    let Some((image, path)) = missing_image(store, m) else {
        return Ok(());
    };
    let (sha256, bytes) = download(os, src, dir, super::SERVER_IMAGE, image.bytes, report)?;
    if sha256 != image.sha256 || bytes != image.bytes {
        return Err(mismatch(
            src,
            super::SERVER_IMAGE,
            format!(
                "{bytes} bytes with sha256 {sha256}; the manifest says {} with {}",
                image.bytes, image.sha256
            ),
        ));
    }
    let images = store.images_dir();
    std::fs::create_dir_all(&images).map_err(|e| PropelError::io("create", &images, e))?;
    crate::fsx::publish(&dir.join(super::SERVER_IMAGE), &path, 0o444)
}

/// The tier as this host records it: where it pulled it from.
fn local_tier(mut tier: RemoteTier, src: &Source) -> RemoteTier {
    tier.store.clone_from(&src.store);
    tier.key_prefix.clone_from(&src.prefix);
    tier.public = src.public;
    // Never the publisher's own word for it.
    tier.trusted = src.public && src.trusted;
    tier
}

/// Whether `local`'s remote tier is `src`'s public snapshot pulled without trusting its
/// publisher, and `src` (pulled again with `--trust-publisher`) now trusts it.
fn untrusted_from(local: &Manifest, src: &RemoteTier) -> bool {
    src.trusted
        && local
            .artifacts
            .mem
            .tiers
            .remote
            .as_ref()
            .is_some_and(|r| r.public && !r.trusted && r.store == src.store && r.key_prefix == src.key_prefix)
}

/// Rewrites `m`'s image paths to where this store keeps them: a server image under `images/`
/// by its file name (which must be a bake key's), the rootfs at the installed path of the
/// snapshot's `assets_hash`. Any other image is `unsupported_snapshot`.
pub fn confine_images(store: &Store, m: &mut Manifest) -> Result<()> {
    let assets = crate::assets::AssetStore::new(&store.home);
    let unsupported = |i: usize, path: &str| PropelError::UnsupportedSnapshot {
        id: m.id.clone(),
        reasons: vec![propel_proto::api::IneligibleReason {
            field: format!("artifacts.images[{i}].path"),
            kind: propel_proto::api::IneligibleKind::Unsupported,
            snapshot: Some(path.into()),
            host: Some(store.images_dir().display().to_string().into()),
        }],
    };
    let mut images = m.artifacts.images.clone();
    for (i, img) in images.iter_mut().enumerate() {
        let local = match &img.role {
            crate::manifest::ImageRole::Server => Path::new(&img.path)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| n.ends_with(".ext4") && Store::image_key(n).is_some())
                .map(|n| store.images_dir().join(n))
                .ok_or_else(|| unsupported(i, &img.path))?,
            crate::manifest::ImageRole::Rootfs => assets.rootfs(&m.fingerprint.assets_hash),
            _ => return Err(unsupported(i, &img.path)),
        };
        img.path = local.to_string_lossy().into_owned();
    }
    m.artifacts.images = images;
    Ok(())
}

/// Refuses a public source whose publisher the operator didn't vouch for: a snapshot's
/// `vmstate` names the host files Firecracker opens (as root, with no jailer yet), so a crafted
/// one could open any host drive.
pub fn check_trust(src: &Source) -> Result<()> {
    if src.public && !src.trusted {
        return Err(PropelError::InvalidArgument(format!(
            "{}/{} is a public snapshot: restoring it runs its publisher's VM state as root on this \
             host. Pull it only from a publisher you trust, with `--trust-publisher` \
             (API: \"trust_publisher\": true)",
            src.store, src.prefix
        )));
    }
    Ok(())
}

/// Pulls snapshot `id` from `src` into the local store (`chunks`: the whole memory too). A
/// snapshot already here gains what it lacks — its chunks, its server image or the remote tier — under
/// its tier lock; one that is a different snapshot under the same id is refused. Takes no store lock:
/// the caller holds it (shared).
pub fn pull(
    store: &Store,
    os: &dyn ObjectStore,
    src: &Source,
    id: &str,
    chunks: bool,
    cancel: &AtomicBool,
) -> Result<(Manifest, PullReport)> {
    check_trust(src)?;
    let t = Instant::now();
    let mut report = PullReport::default();
    let (mut remote, tier) = fetch_manifest(os, src, id)?;
    // A publisher's manifest names its images by its own paths: they become this store's own
    // (a server image by its content-addressed name, the rootfs its `assets_hash` installs),
    // never a host path the manifest made up — they are drives a VM opens as root.
    confine_images(store, &mut remote)?;
    report.downloaded.push(store::MANIFEST.into());
    let tier = local_tier(tier, src);
    let cancelled = || {
        cancel
            .load(Ordering::SeqCst)
            .then(|| PropelError::Internal(format!("{id}: the pull was cancelled")))
    };

    if let Ok(local) = snapshots::load(store, id) {
        if local.fingerprint_hash != remote.fingerprint_hash
            || local.artifacts.vmstate.sha256 != remote.artifacts.vmstate.sha256
        {
            return Err(PropelError::InvalidArgument(format!(
                "a different snapshot {id} is here already: `propel-engine snapshots rm {id}` first"
            )));
        }
        let want_chunks = chunks && !snapshots::disk_ready(&local);
        let want_tier = crate::eligibility::remote_ready(&local).is_none();
        let want_trust = untrusted_from(&local, &tier);
        let want_image = missing_image(store, &remote).is_some();
        if !want_chunks && !want_tier && !want_trust && !want_image {
            report.already = true;
            report.ms = crate::boot::ms(t.elapsed());
            return Ok((local, report));
        }
        let dir = store.snapshot_dir(id);
        // Into a temp sibling first: the manifest never names a disk tier that isn't whole, and
        // the files move in only under the tier lock (below).
        let tmp = store.snapshot_staging(&store::op_id());
        let _tmp = RemoveOnDrop::new(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|e| PropelError::io("create", &tmp, e))?;
        fetch_image(store, os, src, &tmp, &remote, &mut report)?;
        let disk = if want_chunks {
            download(os, src, &tmp, store::MEM_INDEX, SMALL_OBJECT_LIMIT, &mut report)?;
            let index = read_index(&tmp.join(store::MEM_INDEX), &tier, remote.artifacts.mem.bytes)
                .map_err(|why| mismatch(src, store::MEM_INDEX, why))?;
            if let Some(e) = cancelled() {
                return Err(e);
            }
            Some(download_chunks(os, src, &tmp, &tier, index, &mut report)?)
        } else {
            None
        };
        let _l = crate::fsx::lock_file(&snapshots::tier_lock_path(store, id))?;
        let mut now = snapshots::load(store, id)?;
        if now.artifacts.mem.tiers.remote.is_none() {
            now.artifacts.mem.tiers.remote = Some(tier);
        } else if untrusted_from(&now, &tier)
            && let Some(r) = now.artifacts.mem.tiers.remote.as_mut()
        {
            // Pulled again from the same publisher, now trusted: restorable from here on.
            r.trusted = true;
        }
        // A disk tier made (or being made) meanwhile stays; ours goes with the temp dir.
        if let Some(d) = disk
            && !snapshots::disk_ready(&now)
            && !snapshots::disk_pending(&now)
        {
            for name in [store::MEM_INDEX, store::MEM_CHUNKS] {
                let (from, to) = (tmp.join(name), dir.join(name));
                std::fs::rename(&from, &to).map_err(|e| PropelError::io("rename", &from, e))?;
            }
            crate::fsx::sync_dir(&dir)?;
            now.artifacts.mem.tiers.disk = Some(d);
        }
        snapshots::write_manifest(store, &now)?;
        report.ms = crate::boot::ms(t.elapsed());
        return Ok((now, report));
    }

    let staging = store.snapshot_staging(&store::op_id());
    std::fs::create_dir_all(&staging).map_err(|e| PropelError::io("create", &staging, e))?;
    let guard = RemoveOnDrop::new(&staging);
    let (sha, n) = download(
        os,
        src,
        &staging,
        store::VMSTATE,
        remote.artifacts.vmstate.bytes,
        &mut report,
    )?;
    if sha != remote.artifacts.vmstate.sha256 || n != remote.artifacts.vmstate.bytes {
        return Err(mismatch(
            src,
            store::VMSTATE,
            format!(
                "{n} bytes with sha256 {sha}; the manifest says {} with {}",
                remote.artifacts.vmstate.bytes, remote.artifacts.vmstate.sha256
            ),
        ));
    }
    download(
        os,
        src,
        &staging,
        store::MEM_INDEX,
        SMALL_OBJECT_LIMIT,
        &mut report,
    )?;
    let index = read_index(&staging.join(store::MEM_INDEX), &tier, remote.artifacts.mem.bytes)
        .map_err(|why| mismatch(src, store::MEM_INDEX, why))?;
    for (name, limit) in super::OPTIONAL {
        download_optional(os, src, &staging, name, limit, &mut report);
    }
    if let Some(e) = cancelled() {
        return Err(e);
    }
    fetch_image(store, os, src, &staging, &remote, &mut report)?;
    if let Some(e) = cancelled() {
        return Err(e);
    }
    let mut m = remote;
    m.artifacts.mem.tiers.hot = None;
    m.artifacts.mem.tiers.disk = if chunks {
        Some(download_chunks(os, src, &staging, &tier, index, &mut report)?)
    } else {
        None
    };
    m.artifacts.mem.tiers.remote = Some(tier);
    if let Some(e) = cancelled() {
        return Err(e);
    }
    snapshots::commit(store, &staging, &m)?;
    guard.disarm();
    report.ms = crate::boot::ms(t.elapsed());
    Ok((m, report))
}

#[cfg(test)]
mod tests;
