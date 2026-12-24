//! Test fixtures shared by the remote modules' tests: a store with a committed snapshot whose
//! memory has a real `propel.chunks/v1` disk tier, and a config for an in-memory store.

use super::{Addressing, RemoteConfig};
use crate::chunks::ChunkIndex;
use crate::digest::Sha256Hex;
use crate::first::First;
use crate::manifest::{DiskTier, DiskTierState, ImageRole, Manifest};
use crate::store::{self, Store};
use serde_json::Map;

pub const ID: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";
/// 4 KiB pages keep the fixtures small.
pub const PAGE: u64 = 4096;

/// Five pages: data, zeros (omitted), data, zeros, a short data tail.
pub fn image() -> Vec<u8> {
    let mut v = vec![0u8; 4 * PAGE as usize + 100];
    for (i, b) in v.iter_mut().enumerate().take(PAGE as usize) {
        *b = (i % 251) as u8 + 1;
    }
    v[2 * PAGE as usize + 17] = 0x5a;
    v[4 * PAGE as usize + 99] = 3;
    v
}

/// What the snapshot's last wake asked for.
pub fn first() -> First {
    First::unknown(PAGE).next(vec![4, 0])
}

pub fn cfg() -> RemoteConfig {
    RemoteConfig::parse(
        "https://objects.example.com/bkt/pre",
        Addressing::Path,
        None,
        None,
    )
    .unwrap()
}

/// A fresh store (and the temp dir holding it).
pub fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(&d.path().join("home"), &d.path().join("run"));
    std::fs::create_dir_all(s.snapshots_dir()).unwrap();
    (d, s)
}

/// The chunks of [`image`] and their index.
pub fn chunks() -> (ChunkIndex, Vec<u8>) {
    let mut out = Vec::new();
    let index = crate::chunks::write_chunks(&image()[..], PAGE, &mut out).unwrap();
    (index, out)
}

/// Commits snapshot [`ID`] in `s`: a vmstate, a boot log, a list of what its last wake asked for
/// ([`first`]), and [`image`]'s disk tier (no hot tier). Returns its manifest.
pub fn commit(s: &Store) -> Manifest {
    commit_as(s, ID)
}

pub fn commit_as(s: &Store, id: &str) -> Manifest {
    let mut m = crate::manifest::tests::sample_in(s);
    m.id = id.to_owned();
    let dir = s.snapshot_dir(id);
    std::fs::create_dir_all(&dir).unwrap();
    let vmstate = b"vmstate bytes".to_vec();
    std::fs::write(dir.join(store::VMSTATE), &vmstate).unwrap();
    std::fs::write(dir.join(store::BOOT_LOG), b"booted\n").unwrap();
    first().write(&dir).unwrap();
    let (index, chunks) = chunks();
    let json = index.to_json();
    std::fs::write(dir.join(store::MEM_INDEX), &json).unwrap();
    std::fs::write(dir.join(store::MEM_CHUNKS), &chunks).unwrap();
    m.artifacts.vmstate.sha256 = Sha256Hex::of(&vmstate);
    m.artifacts.vmstate.bytes = vmstate.len() as u64;
    m.artifacts.mem.bytes = index.total_bytes;
    m.artifacts.mem.tiers.hot = None;
    m.artifacts.mem.tiers.remote = None;
    m.artifacts.mem.tiers.disk = Some(DiskTier {
        state: DiskTierState::Ready,
        format: index.format.clone(),
        page_bytes: index.page_bytes,
        compression: index.compression.clone(),
        bytes: chunks.len() as u64,
        index_sha256: Sha256Hex::of(&json),
        extra: Map::new(),
    });
    m.seal().unwrap();
    crate::snapshots::write_manifest(s, &m).unwrap();
    m
}

/// [`commit`], as a build makes it of a base: its server image is named by its content.
pub fn commit_layered(s: &Store) -> Manifest {
    commit_with(s, &Store::content_key(&Sha256Hex::of(SERVER_DIR)))
}

/// What is in [`commit_layered`]'s server image.
pub const SERVER_DIR: &[u8] = b"a server directory";

/// [`commit_layered`], but that its server image is called `key`.
pub fn commit_with(s: &Store, key: &crate::digest::Digest) -> Manifest {
    let mut m = commit(s);
    let image = m
        .artifacts
        .images
        .iter_mut()
        .find(|i| i.role == ImageRole::Server)
        .unwrap();
    image.path = s.image(key).to_string_lossy().into_owned();
    std::fs::create_dir_all(s.images_dir()).unwrap();
    std::fs::write(&image.path, SERVER_DIR).unwrap();
    (image.bytes, image.sha256) = (SERVER_DIR.len() as u64, Sha256Hex::of(SERVER_DIR));
    m.extra.insert(
        crate::layers::LAYERING.into(),
        serde_json::json!({"used": true, "late": ["Mine"]}),
    );
    m.seal().unwrap();
    crate::snapshots::write_manifest(s, &m).unwrap();
    m
}
