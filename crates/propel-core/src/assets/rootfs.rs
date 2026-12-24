//! The guest root filesystem (spec §2.4 steps 2–5): OCI layers extracted with ownership
//! preserved, Temurin at `/opt/jdk`, the fonts it draws with, Propel's guest payload on top, then
//! `mke2fs -d` — no loop mount, no Docker, no debootstrap.
//!
//! Every path is resolved *inside* the build root: symlinks are followed as the guest would follow
//! them (an absolute target restarts at the build root), so neither a hostile layer nor Debian's
//! merged-`/usr` links (`sbin -> usr/sbin`) can write outside it.

use super::GuestPayload;
use crate::digest::{Digest, Sha256Hex};
use crate::fsx::remove_any;
use crate::{PropelError, fsx};
use propel_proto::guest;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// A file Propel writes into every rootfs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootfsFile {
    /// Path inside the guest, relative to `/`.
    pub path: &'static str,
    pub mode: u32,
    pub bytes: &'static [u8],
}

/// `guest/rootfs/`, embedded. `java.security.override` sets the positive *and* negative DNS
/// cache TTL to 0 (`-Dsun.net.inetaddr.negative.ttl` is silently ignored [B]). `/etc/hosts` is
/// a link to [`HOSTS_TARGET`]. Without `fontconfig.properties` the JVM, which finds no fontconfig in
/// the image, loads no font at all, not even a TTF that a plugin brings.
pub const ROOTFS_FILES: &[RootfsFile] = &[
    RootfsFile {
        path: "etc/hostname",
        mode: 0o644,
        bytes: include_bytes!("../../../../guest/rootfs/etc/hostname"),
    },
    RootfsFile {
        path: JAVA_SECURITY_PATH,
        mode: 0o644,
        bytes: include_bytes!("../../../../guest/rootfs/opt/propel/java.security.override"),
    },
    RootfsFile {
        path: "opt/jdk/conf/fonts/fontconfig.properties",
        mode: 0o644,
        bytes: include_bytes!("../../../../guest/rootfs/opt/jdk/conf/fonts/fontconfig.properties"),
    },
];

/// Where the guest's fonts are, as `fontconfig.properties` names them.
pub const FONT_DIR: &str = "usr/share/fonts/truetype/dejavu";
/// What the image takes from the [`FontsAsset`](super::FontsAsset)'s zip: the path in it (below
/// its top directory) and the one in the guest. The licence asks to go wherever the fonts go.
pub const FONT_FILES: &[(&str, &str)] = &[
    ("ttf/DejaVuSans.ttf", FONT_DIR),
    ("ttf/DejaVuSans-Bold.ttf", FONT_DIR),
    ("ttf/DejaVuSansMono.ttf", FONT_DIR),
    ("ttf/DejaVuSansMono-Bold.ttf", FONT_DIR),
    ("ttf/DejaVuSerif.ttf", FONT_DIR),
    ("ttf/DejaVuSerif-Bold.ttf", FONT_DIR),
    ("LICENSE", "usr/share/doc/fonts-dejavu"),
];
const FONT_MODE: u32 = 0o644;
/// The largest font file is under 1 MiB.
const MAX_FONT_BYTES: u64 = 8 << 20;

/// `/a/b` → `a/b`: the guest's absolute paths, relative to the tree the image is built from.
const fn relative(abs: &'static str) -> &'static str {
    match abs.as_bytes().split_first() {
        Some((b'/', rest)) => match std::str::from_utf8(rest) {
            Ok(r) => r,
            Err(_) => panic!("a str minus its leading '/' is UTF-8"),
        },
        _ => panic!("guest paths are absolute"),
    }
}

pub const GUEST_INIT_PATH: &str = relative(guest::GUEST_INIT);
pub const GUEST_INIT_MODE: u32 = 0o755;
pub const AGENT_PATH: &str = relative(guest::AGENT_JAR);
pub const AGENT_MODE: u32 = 0o644;
pub const FLUSH_PATH: &str = relative(guest::FLUSH_JAR);
pub const RENEW_PATH: &str = relative(guest::RENEW_JAR);
pub const LOAD_PATH: &str = relative(guest::LOAD_JAR);
/// What a recipe's own `-javaagent:` must not name (a second copy of one of Propel's agents).
pub const AGENT_FILE_STEMS: [&str; 3] = ["propel-guard-agent", "propel-renew-agent", "propel-load-agent"];
pub const JAVA_SECURITY_PATH: &str = relative(guest::JAVA_SECURITY);
pub const JDK_DIR: &str = relative(guest::JDK_DIR);
/// `/etc/resolv.conf` → `/run/resolv.conf`, which the guest init writes per boot (§4.2).
pub const RESOLV_TARGET: &str = guest::RESOLV_CONF;
/// `/etc/hosts` → `/run/hosts`, likewise: the mandatory base entries (without them Paper's
/// `getLocalHost` stalls for minutes offline [A f9]) and what a boot adds (spec §5.4.5).
pub const HOSTS_TARGET: &str = guest::HOSTS;
/// The links the root carries into `/run`, which the guest init fills per boot.
pub const RUN_LINKS: &[(&str, &str)] = &[("etc/resolv.conf", RESOLV_TARGET), ("etc/hosts", HOSTS_TARGET)];
/// Mount points the guest init needs on the read-only root (§4.1), with their modes.
pub const MOUNT_POINTS: &[(&str, u32)] = &[
    ("proc", 0o555),
    ("sys", 0o555),
    ("dev", 0o755),
    ("run", 0o755),
    ("tmp", 0o1777),
    (relative(guest::SERVER_LOWER_DIR), 0o755),
    (relative(guest::SERVER_DIR), 0o755),
];
/// Docker build debris a base image may carry, removed from the root.
pub const DEBRIS: &[&str] = &[".dockerenv", ".dockerinit"];
/// Headroom on top of the tree size (spec §2.4 step 4: du + 200 MiB).
pub const HEADROOM_MIB: u64 = 200;
/// `mke2fs` flags besides the per-image UUID, hash seed, tree, image and size.
pub const MKE2FS_FLAGS: &[&str] = &["-q", "-F", "-t", "ext4", "-L", "propel-root", "-m", "0"];
/// `mke2fs -E` options, before the hash seed.
pub const MKE2FS_EXTENDED: &str = "root_owner=0:0";

/// Everything about the image's shape besides its inputs' bytes, for `assets_hash`: change any
/// of these and the image changes, so its name must too.
pub fn layout() -> serde_json::Value {
    let files: serde_json::Map<String, serde_json::Value> = ROOTFS_FILES
        .iter()
        .map(|f| {
            let v = serde_json::json!({ "sha256": Sha256Hex::of(f.bytes), "mode": f.mode });
            (f.path.to_owned(), v)
        })
        .collect();
    serde_json::json!({
        "guest_init": { "path": GUEST_INIT_PATH, "mode": GUEST_INIT_MODE },
        "guard_agent": { "path": AGENT_PATH, "mode": AGENT_MODE },
        "flush_plugin": { "path": FLUSH_PATH, "mode": AGENT_MODE },
        "renew_agent": { "path": RENEW_PATH, "mode": AGENT_MODE },
        "load_agent": { "path": LOAD_PATH, "mode": AGENT_MODE },
        "files": files,
        "fonts": { "files": FONT_FILES, "mode": FONT_MODE },
        "jdk_dir": JDK_DIR,
        "resolv_conf": RESOLV_TARGET,
        "hosts": HOSTS_TARGET,
        "mount_points": MOUNT_POINTS,
        "debris": DEBRIS,
        "mke2fs": { "flags": MKE2FS_FLAGS, "extended": MKE2FS_EXTENDED, "headroom_mib": HEADROOM_MIB },
    })
}

/// Splits a tar/guest path into normal components; `None` for `..`, which a layer never needs.
fn components(rel: &Path) -> Option<Vec<PathBuf>> {
    let mut out = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(n) => out.push(PathBuf::from(n)),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Resolves `rel` (relative to the guest `/`) to a host path under `root`, following symlinks
/// in every component *except the last* the way the guest would: an absolute target restarts at
/// `root`, and `..` never climbs above it.
pub fn resolve_in_root(root: &Path, rel: &Path) -> crate::Result<PathBuf> {
    let bad = || PropelError::Internal(format!("unsafe path {:?} in the rootfs", rel.display()));
    let parent = std::ffi::OsStr::new("..");
    let mut todo: Vec<std::ffi::OsString> = components(rel)
        .ok_or_else(bad)?
        .into_iter()
        .rev()
        .map(PathBuf::into_os_string)
        .collect();
    let mut cur: Vec<std::ffi::OsString> = Vec::new();
    let mut hops = 0;
    let host = |cur: &[std::ffi::OsString]| -> PathBuf {
        std::iter::once(root.as_os_str())
            .chain(cur.iter().map(|c| c.as_os_str()))
            .collect()
    };
    while let Some(c) = todo.pop() {
        if c == parent {
            cur.pop();
            continue;
        }
        if todo.is_empty() {
            cur.push(c);
            break;
        }
        cur.push(c);
        let candidate = host(&cur);
        if fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_symlink()) {
            hops += 1;
            if hops > 40 {
                return Err(PropelError::Internal(format!(
                    "symlink loop resolving {}",
                    rel.display()
                )));
            }
            let target = fs::read_link(&candidate).map_err(|e| PropelError::io("readlink", &candidate, e))?;
            cur.pop();
            if target.is_absolute() {
                cur.clear();
            }
            for t in target.components().rev() {
                match t {
                    Component::Normal(n) => todo.push(n.to_os_string()),
                    Component::ParentDir => todo.push(parent.to_os_string()),
                    _ => {}
                }
            }
        }
    }
    Ok(host(&cur))
}

/// How a tarball maps onto the guest tree.
#[derive(Debug, Clone, Copy)]
pub struct TarMapping<'a> {
    /// Strip this leading directory (Temurin's `jdk-25…/`); entries outside it are skipped.
    pub strip: Option<&'a str>,
    /// Then place under this guest directory.
    pub prefix: Option<&'a str>,
    /// Apply OCI whiteouts (`.wh.NAME`, `.wh..wh..opq`).
    pub whiteouts: bool,
    /// Keep the archive's uid/gid (needs root); otherwise files belong to the extracting user.
    pub preserve_owner: bool,
}

fn map_path(m: &TarMapping, raw: &Path) -> Option<PathBuf> {
    let parts = components(raw)?;
    let parts = match m.strip {
        Some(s) => {
            let (first, rest) = parts.split_first()?;
            if first.as_os_str() != s {
                return None;
            }
            rest.to_vec()
        }
        None => parts,
    };
    let mut out: PathBuf = m.prefix.map(PathBuf::from).unwrap_or_default();
    out.extend(parts);
    Some(out)
}

/// Applies `rel` if it is an OCI whiteout (`.wh.NAME` deletes NAME, `.wh..wh..opq` empties its
/// directory); `false` for an ordinary entry.
fn apply_whiteout(root: &Path, rel: &Path) -> crate::Result<bool> {
    let Some(target) = rel
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|n| n.strip_prefix(".wh."))
    else {
        return Ok(false);
    };
    // The whiteout's own path, unresolved in its last component: its parent is the directory.
    let wh = resolve_in_root(root, rel)?;
    let dir = wh.parent().unwrap_or(root);
    if target == ".wh..opq" {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                remove_any(&e.path())?;
            }
        }
    } else {
        remove_any(&dir.join(target))?;
    }
    Ok(true)
}

/// Extracts a tar stream into the guest tree at `root`. Returns the number of entries applied.
pub fn apply_tar(root: &Path, reader: impl Read, m: &TarMapping) -> crate::Result<u64> {
    let mut ar = tar::Archive::new(reader);
    ar.set_preserve_ownerships(m.preserve_owner);
    let mut n = 0;
    let entries = ar.entries().map_err(|e| PropelError::io("read tar", root, e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| PropelError::io("read tar entry in", root, e))?;
        let raw = entry
            .path()
            .map_err(|e| PropelError::io("tar path in", root, e))?
            .into_owned();
        let Some(rel) = map_path(m, &raw) else {
            if components(&raw).is_none() {
                return Err(PropelError::Internal(format!(
                    "tar entry {} escapes the root",
                    raw.display()
                )));
            }
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue; // the archive's own top directory, when nothing prefixes it
        }
        if m.whiteouts && apply_whiteout(root, &rel)? {
            n += 1;
            continue;
        }
        let dst = resolve_in_root(root, &rel)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| PropelError::io("mkdir", parent, e))?;
        }
        let kind = entry.header().entry_type();
        match fs::symlink_metadata(&dst) {
            Ok(meta) if meta.is_dir() && kind.is_dir() => {}
            Ok(_) => remove_any(&dst)?,
            Err(_) => {}
        }
        if kind.is_hard_link() {
            let target = entry
                .link_name()
                .map_err(|e| PropelError::io("tar link in", root, e))?
                .ok_or_else(|| PropelError::Internal(format!("hard link {} has no target", raw.display())))?
                .into_owned();
            let target_rel = map_path(m, &target).ok_or_else(|| {
                PropelError::Internal(format!(
                    "hard link target {} is outside the archive root",
                    target.display()
                ))
            })?;
            let src = resolve_in_root(root, &target_rel)?;
            fs::hard_link(&src, &dst).map_err(|e| PropelError::io("link", &dst, e))?;
        } else {
            entry.set_preserve_permissions(true);
            entry.set_preserve_mtime(true);
            entry.set_unpack_xattrs(false);
            entry
                .unpack(&dst)
                .map_err(|e| PropelError::io("unpack", &dst, e))?;
        }
        n += 1;
    }
    Ok(n)
}

fn chown_root(p: &Path, enabled: bool) -> crate::Result<()> {
    if enabled {
        fsx::lchown(p, Some(0), Some(0)).map_err(|e| PropelError::io("chown", p, e))?;
    }
    Ok(())
}

/// Writes one payload file (parents created 0755, owned by root when `as_root`).
fn put_file(root: &Path, rel: &str, bytes: &[u8], mode: u32, as_root: bool) -> crate::Result<()> {
    let dst = resolve_in_root(root, Path::new(rel))?;
    if let Some(parent) = dst.parent() {
        mkdirs(root, parent, as_root)?;
    }
    remove_any(&dst)?;
    fs::write(&dst, bytes).map_err(|e| PropelError::io("write", &dst, e))?;
    fsx::chmod(&dst, mode)?;
    chown_root(&dst, as_root)
}

fn mkdirs(root: &Path, dir: &Path, as_root: bool) -> crate::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(p) = dir.parent().filter(|p| p.starts_with(root)) {
        mkdirs(root, p, as_root)?;
    }
    fs::create_dir(dir).map_err(|e| PropelError::io("mkdir", dir, e))?;
    fsx::chmod(dir, 0o755)?;
    chown_root(dir, as_root)
}

/// Step 3: Propel's payload over the extracted base + JDK.
pub fn overlay_payload(root: &Path, payload: &GuestPayload, as_root: bool) -> crate::Result<()> {
    put_file(
        root,
        GUEST_INIT_PATH,
        &payload.guest_init,
        GUEST_INIT_MODE,
        as_root,
    )?;
    put_file(root, AGENT_PATH, &payload.agent_jar, AGENT_MODE, as_root)?;
    put_file(root, FLUSH_PATH, &payload.flush_jar, AGENT_MODE, as_root)?;
    put_file(root, RENEW_PATH, &payload.renew_jar, AGENT_MODE, as_root)?;
    put_file(root, LOAD_PATH, &payload.load_jar, AGENT_MODE, as_root)?;
    for f in ROOTFS_FILES {
        put_file(root, f.path, f.bytes, f.mode, as_root)?;
    }
    for (link, target) in RUN_LINKS {
        let at = resolve_in_root(root, Path::new(link))?;
        remove_any(&at)?;
        fsx::symlink(target, &at).map_err(|e| PropelError::io("symlink", &at, e))?;
        chown_root(&at, as_root)?;
    }
    for (dir, mode) in MOUNT_POINTS {
        let d = resolve_in_root(root, Path::new(dir))?;
        // The guest mounts over these, so each must be a real directory: anything else there
        // (a layer's symlink, which chmod would follow out of the root) is replaced.
        if !fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) {
            remove_any(&d)?;
        }
        mkdirs(root, &d, as_root)?;
        fsx::chmod(&d, *mode)?;
    }
    for debris in DEBRIS {
        remove_any(&root.join(debris))?;
    }
    Ok(())
}

/// Puts [`FONT_FILES`] of the fonts' zip, all of them, into the tree.
pub fn install_fonts(root: &Path, zip: &Path, strip: &str, as_root: bool) -> crate::Result<()> {
    let bad = |m: String| PropelError::Internal(format!("{}: {m}", zip.display()));
    let mut fonts = crate::jar::open(zip).map_err(bad)?;
    for (member, dir) in FONT_FILES {
        let name = format!("{strip}/{member}");
        let bytes = fonts
            .read(&name, MAX_FONT_BYTES)
            .map_err(bad)?
            .ok_or_else(|| bad(format!("the fonts' zip has no {name}")))?;
        let file = member.rsplit('/').next().unwrap_or(member);
        put_file(root, &format!("{dir}/{file}"), &bytes, FONT_MODE, as_root)?;
    }
    Ok(())
}

/// Bytes the tree occupies, rounded up per inode to 4 KiB blocks (an ext4 `du`).
pub fn tree_bytes(dir: &Path) -> crate::Result<u64> {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        total += 4096;
        for e in fs::read_dir(&d).map_err(|e| PropelError::io("read", &d, e))? {
            let e = e.map_err(|e| PropelError::io("read", &d, e))?;
            let m = fs::symlink_metadata(e.path()).map_err(|er| PropelError::io("stat", &e.path(), er))?;
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.len().div_ceil(4096).max(1) * 4096;
            }
        }
    }
    Ok(total)
}

/// Image size: tree + headroom, in MiB.
pub fn image_mib(tree_bytes: u64) -> u64 {
    crate::tool::image_mib(tree_bytes, HEADROOM_MIB)
}

/// A filesystem UUID derived from `assets_hash` (RFC 4122 variant, version 8 "custom"), so a
/// given asset set always carries the same UUID.
pub fn uuid_for(assets_hash: &Digest) -> String {
    let mut b = [0u8; 16];
    b.copy_from_slice(&assets_hash.0[..16]);
    b[6] = (b[6] & 0x0f) | 0x80;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// How `mke2fs` makes the image in step 4.
pub fn mke2fs_options(assets_hash: &Digest) -> Vec<String> {
    let uuid = uuid_for(assets_hash);
    let mut args: Vec<String> = MKE2FS_FLAGS.iter().map(|s| (*s).to_owned()).collect();
    args.extend([
        "-U".into(),
        uuid.clone(),
        "-E".into(),
        format!("{MKE2FS_EXTENDED},hash_seed={uuid}"),
    ]);
    args
}

/// Step 4: packs `dir` into an ext4 image at `img`.
pub fn mke2fs(dir: &Path, img: &Path, assets_hash: &Digest) -> crate::Result<u64> {
    let size = image_mib(tree_bytes(dir)?);
    crate::tool::mke2fs(&mke2fs_options(assets_hash), dir, img, size)?;
    Ok(size)
}

#[cfg(all(test, unix))]
pub(crate) mod tests;
