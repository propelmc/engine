//! Remote memory tiers (spec §3.1–3.4): snapshots in an S3-compatible object store (S3 with
//! SigV4, R2, MinIO), or behind a plain `http(s)://` URL read without credentials.
//!
//! - [`ObjectStore`] / [`RangeGet`]: what Propel asks of a store. [`http::HttpStore`] speaks
//!   HTTP/1.1 (keep-alive, at most [`POOL`] idle connections, Range GETs bounded per request) and
//!   signs with [`sigv4`] when it has credentials; [`mem::MemStore`] is the in-memory store tests
//!   drive faults through.
//! - [`chunks::RemoteChunks`]: the `PageSource` a lazy restore pages from — `propel.chunks/v1`
//!   frames fetched by range, each verified against the index's sha256 before decompression,
//!   with bounded retries ([`chunks::FetchPolicy`]) and an instance-wide stall budget.
//! - [`push`], [`pull`], [`gc`] and [`lease`]: the layout below, written immutably and manifest
//!   last; pins (leases) and remote GC.
//!
//! **Layout** (under the configured prefix):
//!
//! ```text
//! snapshots/<fingerprint_hash>/<snapshot_id>/{vmstate, mem.index.json, mem.chunks, boot.log, mem.first.json, manifest.json}
//!                                        and server.ext4 ([`image_of`])
//! leases/<snapshot_id>/<host_id>        {"expires_at": …}
//! ```
//!
//! **Credentials** come from the daemon's environment (`PROPEL_REMOTE_ACCESS_KEY_ID` /
//! `PROPEL_REMOTE_SECRET_ACCESS_KEY`, else `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`, and
//! `…_SESSION_TOKEN`), never from a URL and never into a manifest: a remote tier records only its
//! store's identity ([`RemoteConfig::store_id`]) and key prefix.

pub mod chunks;
pub mod gc;
pub mod http;
pub mod lease;
#[cfg(any(test, feature = "testkit"))]
pub mod mem;
pub mod pull;
pub mod push;
pub mod sigv4;
#[cfg(test)]
pub(crate) mod testkit;

use crate::digest::Sha256Hex;
use crate::{PropelError, Result};
use jiff::Timestamp;
use std::io::{Read, Write};
use std::path::Path;

/// Idle keep-alive connections an [`http::HttpStore`] keeps per host. The threads that load a waking
/// server's memory ([`chunks::HELPERS`]) hand theirs back all at once, and one that isn't kept costs the
/// next request a handshake: with 4 of them, 480 chunks took 200 connections. This is for four servers
/// that wake at the same time.
pub const POOL: usize = 4 * chunks::HELPERS;

/// Where an object store keeps what Propel pushes, and how to talk to it.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteConfig {
    /// `http(s)://host[:port]`, no path.
    pub endpoint: String,
    /// The bucket in the path (path-style addressing); `None` when the host names it
    /// (virtual-host style) or for a plain URL.
    pub bucket: Option<String>,
    /// Key prefix under the bucket, without leading or trailing `/` (may be empty).
    pub prefix: String,
    /// SigV4's region: `auto` for R2, `us-east-1` by default.
    pub region: String,
    pub credentials: Option<Credentials>,
}

impl std::fmt::Debug for RemoteConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteConfig")
            .field("store", &self.store_id())
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .field("signed", &self.credentials.is_some())
            .finish()
    }
}

/// An access key pair. `Debug` never shows the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key_id", &self.access_key_id)
            .finish_non_exhaustive()
    }
}

/// How the bucket is addressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Addressing {
    /// `https://endpoint/<bucket>/<key>`: R2, MinIO and every S3-compatible store.
    #[default]
    Path,
    /// `https://<bucket>.endpoint/<key>`: the URL's host already names the bucket.
    Virtual,
}

impl std::str::FromStr for Addressing {
    type Err = PropelError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "path" => Ok(Addressing::Path),
            "virtual" => Ok(Addressing::Virtual),
            other => Err(PropelError::InvalidArgument(format!(
                "remote addressing {other:?}: expected `path` or `virtual`"
            ))),
        }
    }
}

/// The region a store signs for when none is given (R2 accepts `auto`; S3 needs the bucket's).
pub const DEFAULT_REGION: &str = "us-east-1";

/// `http(s)://host[:port]/path` split into its endpoint and its path segments (no query, no
/// fragment, no userinfo: credentials never ride in a URL).
fn split_url(url: &str) -> Result<(String, Vec<String>)> {
    let bad = |why: &str| PropelError::InvalidArgument(format!("remote URL {url:?}: {why}"));
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| bad("expected http:// or https://"))?;
    if scheme != "http" && scheme != "https" {
        return Err(bad("expected http:// or https://"));
    }
    if rest.contains(['?', '#']) {
        return Err(bad("a query or fragment has no meaning here"));
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        return Err(bad("no host"));
    }
    if authority.contains('@') {
        return Err(bad(
            "credentials go in PROPEL_REMOTE_ACCESS_KEY_ID / PROPEL_REMOTE_SECRET_ACCESS_KEY, never in the URL",
        ));
    }
    if !authority
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
    {
        return Err(bad("the host has characters a host can't have"));
    }
    let segs: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if segs.iter().any(|s| s == "." || s == "..") {
        return Err(bad("`.` and `..` segments are refused"));
    }
    Ok((format!("{scheme}://{}", authority.to_ascii_lowercase()), segs))
}

impl RemoteConfig {
    /// A store from its URL: path-style `https://endpoint/<bucket>[/<prefix>]`, or with
    /// `Virtual` addressing `https://<bucket>.endpoint[/<prefix>]`.
    pub fn parse(
        url: &str,
        addressing: Addressing,
        region: Option<&str>,
        credentials: Option<Credentials>,
    ) -> Result<RemoteConfig> {
        let (endpoint, mut segs) = split_url(url)?;
        let bucket = match addressing {
            Addressing::Path => {
                if segs.is_empty() {
                    return Err(PropelError::InvalidArgument(format!(
                        "remote URL {url:?}: path-style addressing needs the bucket as its first path segment (or --remote-addressing virtual)"
                    )));
                }
                Some(segs.remove(0))
            }
            Addressing::Virtual => None,
        };
        Ok(RemoteConfig {
            endpoint,
            bucket,
            prefix: segs.join("/"),
            region: region
                .filter(|r| !r.is_empty())
                .unwrap_or(DEFAULT_REGION)
                .to_owned(),
            credentials,
        })
    }

    /// The daemon's store from `propel-engine serve`'s flags and its environment (credentials only
    /// from there).
    pub fn from_env(
        url: &str,
        addressing: Addressing,
        region: Option<&str>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<RemoteConfig> {
        let region = region
            .map(str::to_owned)
            .or_else(|| env("PROPEL_REMOTE_REGION"))
            .or_else(|| env("AWS_REGION"));
        RemoteConfig::parse(url, addressing, region.as_deref(), credentials_from(env)?)
    }

    /// A public snapshot directory (`https://host/a/b/snapshots/<fp>/<id>/`): no bucket, no
    /// credentials, its whole path the key prefix.
    pub fn public(url: &str) -> Result<RemoteConfig> {
        let (endpoint, segs) = split_url(url)?;
        Ok(RemoteConfig {
            endpoint,
            bucket: None,
            prefix: segs.join("/"),
            region: DEFAULT_REGION.into(),
            credentials: None,
        })
    }

    /// The store's identity, as remote tiers record it: endpoint and bucket, never credentials.
    pub fn store_id(&self) -> String {
        match &self.bucket {
            Some(b) => format!("{}/{b}", self.endpoint),
            None => self.endpoint.clone(),
        }
    }

    /// The full key of `rel` under the prefix.
    pub fn key(&self, rel: &str) -> String {
        if self.prefix.is_empty() {
            rel.to_owned()
        } else {
            format!("{}/{rel}", self.prefix)
        }
    }
}

/// Credentials from the environment: Propel's own names first, then AWS's. One without the
/// other is refused (a half-configured store would sign nothing and fail every request).
pub fn credentials_from(env: &dyn Fn(&str) -> Option<String>) -> Result<Option<Credentials>> {
    let get = |k: &str| env(k).filter(|v| !v.is_empty());
    let pair = |id: &str, secret: &str, token: &str| -> Result<Option<Credentials>> {
        match (get(id), get(secret)) {
            (Some(access_key_id), Some(secret_access_key)) => Ok(Some(Credentials {
                access_key_id,
                secret_access_key,
                session_token: get(token),
            })),
            (None, None) => Ok(None),
            _ => Err(PropelError::InvalidArgument(format!(
                "set both {id} and {secret}, or neither"
            ))),
        }
    };
    match pair(
        "PROPEL_REMOTE_ACCESS_KEY_ID",
        "PROPEL_REMOTE_SECRET_ACCESS_KEY",
        "PROPEL_REMOTE_SESSION_TOKEN",
    )? {
        Some(c) => Ok(Some(c)),
        None => pair("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"),
    }
}

/// What a store said no with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("{0}: no such object")]
    NotFound(String),
    #[error("{key}: HTTP {status}{}", if .body.is_empty() { String::new() } else { format!(" ({})", .body) })]
    Status { key: String, status: u16, body: String },
    /// Connect, TLS, timeout, a short body: the request may succeed again.
    #[error("{key}: {message}")]
    Transport { key: String, message: String },
}

impl StoreError {
    /// Whether the same request may succeed: transport failures, 5xx, 408 and 429.
    pub fn retryable(&self) -> bool {
        match self {
            StoreError::NotFound(_) => false,
            StoreError::Status { status, .. } => *status >= 500 || matches!(status, 408 | 429),
            StoreError::Transport { .. } => true,
        }
    }

    /// As a store failure (`remote_store_failed`), prefixed with what was being done.
    pub fn store_failed(&self, doing: &str) -> PropelError {
        PropelError::RemoteStoreFailed {
            message: format!("{doing}: {self}"),
        }
    }
}

/// One listed object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
    pub last_modified: Option<Timestamp>,
}

/// Byte ranges of one object: all a lazy restore needs.
pub trait RangeGet: Send + Sync + std::fmt::Debug {
    /// `len` bytes of `key` from `off` (exactly: a shorter body is a transport error).
    fn get_range(&self, key: &str, off: u64, len: u64) -> std::result::Result<Vec<u8>, StoreError>;

    /// The same, and how long the answer took to begin: as long as all of it, for one that can't tell.
    fn get_range_timed(
        &self,
        key: &str,
        off: u64,
        len: u64,
    ) -> std::result::Result<(Vec<u8>, std::time::Duration), StoreError> {
        let began = std::time::Instant::now();
        let b = self.get_range(key, off, len)?;
        Ok((b, began.elapsed()))
    }
}

/// The object store operations push, pull, leases and GC use. Keys are full keys in the
/// bucket (the prefix included).
pub trait ObjectStore: RangeGet {
    /// A small object whole (a manifest, an index, a lease).
    fn get(&self, key: &str) -> std::result::Result<Vec<u8>, StoreError>;
    /// An object streamed into `dst`; its length.
    fn get_to(&self, key: &str, dst: &mut dyn Write) -> std::result::Result<u64, StoreError>;
    /// `len` bytes of `body` as `key`, with their sha256 (signed as the payload's hash).
    fn put(
        &self,
        key: &str,
        body: &mut dyn Read,
        len: u64,
        sha256: &Sha256Hex,
    ) -> std::result::Result<(), StoreError>;
    /// The object's size, `None` when there is none.
    fn head(&self, key: &str) -> std::result::Result<Option<u64>, StoreError>;
    /// Removes `key` (a missing one is no error).
    fn delete(&self, key: &str) -> std::result::Result<(), StoreError>;
    /// Every object whose key starts with `prefix`, in key order.
    fn list(&self, prefix: &str) -> std::result::Result<Vec<ObjectInfo>, StoreError>;
}

/// `put` of an in-memory body.
pub fn put_bytes(store: &dyn ObjectStore, key: &str, body: &[u8]) -> std::result::Result<(), StoreError> {
    store.put(key, &mut &body[..], body.len() as u64, &Sha256Hex::of(body))
}

// ---- layout ------------------------------------------------------------------------------------

/// `snapshots/`, relative to the prefix.
pub const SNAPSHOTS: &str = "snapshots";
/// `leases/`, relative to the prefix.
pub const LEASES: &str = "leases";
/// The files of a remote snapshot, in upload order: the manifest last.
pub const OBJECTS: [&str; 6] = [
    crate::store::VMSTATE,
    crate::store::MEM_INDEX,
    crate::store::MEM_CHUNKS,
    crate::store::BOOT_LOG,
    crate::first::FILE,
    crate::store::MANIFEST,
];
/// Those a snapshot may be without, and what each may take on disk: `snapshots inspect` shows the boot log,
/// and a wake is faster with the list of what its server asks for first. No restore needs them, and one that
/// is missing or isn't what it should be never fails a push or a pull. So a new one can be added here: a
/// daemon that doesn't know it doesn't fetch it, and its GC removes whatever is under a snapshot's prefix.
pub const OPTIONAL: [(&str, u64); 2] = [
    (crate::store::BOOT_LOG, SMALL_OBJECT_LIMIT),
    (crate::first::FILE, crate::first::MAX_BYTES),
];
/// What an object that is read whole may take (a manifest, `mem.index.json`, a lease).
pub const SMALL_OBJECT_LIMIT: u64 = 64 << 20;

/// Why a base is neither pushed nor pulled ([`crate::layers::is_base`]).
const IS_A_BASE: &str = "it is a base that builds made for themselves, which only they use and remove. Push a \
                         snapshot that was built";

/// The server image of a snapshot that brings it along ([`image_of`]).
pub const SERVER_IMAGE: &str = "server.ext4";

/// The server image that goes with `m` when it is pushed and pulled: one that is named by its content
/// ([`crate::store::Store::content_key`]), as a base's is, which every snapshot has that was made of it
/// ([`crate::layers`]). Any other is the recipe's own, which a host that restores the snapshot is given as
/// before.
pub fn image_of(m: &crate::manifest::Manifest) -> Option<&crate::manifest::ImageRef> {
    let image = m.artifacts.server_image()?;
    let name = std::path::Path::new(&image.path).file_name()?.to_str()?;
    let key = crate::store::Store::image_key(name).filter(|_| name.ends_with(".ext4"));
    (key == Some(crate::store::Store::content_key(&image.sha256))).then_some(image)
}

/// A snapshot's key prefix: `<prefix>/snapshots/sha256-<fingerprint hash>/<id>`.
pub fn snapshot_prefix(cfg: &RemoteConfig, fingerprint_hash: &crate::digest::Digest, id: &str) -> String {
    cfg.key(&format!("{SNAPSHOTS}/{}/{id}", fingerprint_hash.file_stem()))
}

/// `<prefix>/leases/<snapshot_id>/`.
pub fn lease_prefix(cfg: &RemoteConfig, snapshot: &str) -> String {
    cfg.key(&format!("{LEASES}/{snapshot}/"))
}

/// `<prefix>/leases/<snapshot_id>/<host_id>`.
pub fn lease_key(cfg: &RemoteConfig, snapshot: &str, host: &str) -> String {
    format!("{}{host}", lease_prefix(cfg, snapshot))
}

/// A remote snapshot found by listing: `<fingerprint dir>/<id>` and its objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    /// `<fingerprint dir>/<id>`.
    pub rel: String,
    /// Its key prefix (no trailing `/`).
    pub prefix: String,
    pub objects: Vec<ObjectInfo>,
}

impl Listed {
    pub fn has(&self, name: &str) -> bool {
        self.objects
            .iter()
            .any(|o| o.key == format!("{}/{name}", self.prefix))
    }

    pub fn bytes(&self) -> u64 {
        self.objects.iter().map(|o| o.size).sum()
    }
}

/// Every remote snapshot under the store's `snapshots/`, grouped from one listing (keys that
/// don't fit the layout are ignored, never touched).
pub fn list_snapshots(
    cfg: &RemoteConfig,
    store: &dyn ObjectStore,
) -> std::result::Result<Vec<Listed>, StoreError> {
    let root = cfg.key(&format!("{SNAPSHOTS}/"));
    let mut out: Vec<Listed> = Vec::new();
    for o in store.list(&root)? {
        let Some(rest) = o.key.strip_prefix(&root) else {
            continue;
        };
        let mut parts = rest.splitn(3, '/');
        let (Some(fp), Some(id), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if !crate::store::is_snapshot_id(id) || fp.is_empty() || name.is_empty() || name.contains('/') {
            continue;
        }
        let rel = format!("{fp}/{id}");
        match out.last_mut().filter(|l| l.rel == rel) {
            Some(l) => l.objects.push(o),
            None => out.push(Listed {
                id: id.to_owned(),
                prefix: format!("{root}{rel}"),
                rel,
                objects: vec![o],
            }),
        }
    }
    Ok(out)
}

// ---- this host ---------------------------------------------------------------------------------

/// The file under `$PROPEL_HOME` holding this host's lease name.
pub const HOST_ID_FILE: &str = "remote-host-id";

/// This host's lease name (`h_` + 16 hex digits, random, made once and kept in
/// `$PROPEL_HOME`): stable across restarts, and nothing about the machine leaks into the store.
pub fn host_id(home: &Path) -> Result<String> {
    let path = home.join(HOST_ID_FILE);
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim();
        if is_host_id(s) {
            return Ok(s.to_owned());
        }
    }
    let mut raw = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .map_err(|e| PropelError::io("read", Path::new("/dev/urandom"), e))?;
    let id = format!("h_{}", hex::encode(raw));
    std::fs::create_dir_all(home).map_err(|e| PropelError::io("create", home, e))?;
    crate::fsx::write_atomic(&path, format!("{id}\n").as_bytes(), 0o644)?;
    Ok(id)
}

/// Whether `s` is a host id [`host_id`] makes.
pub fn is_host_id(s: &str) -> bool {
    s.len() == 18 && s.starts_with("h_") && s[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests;
