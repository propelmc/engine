use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::process::Command;

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

/// A tar stream built entry by entry; `raw_name` writes a path verbatim (bypassing the tar
/// crate's own `..` guard) to model a hostile layer.
pub(crate) struct Tar(tar::Builder<Vec<u8>>);

impl Tar {
    pub(crate) fn new() -> Self {
        Tar(tar::Builder::new(Vec::new()))
    }
    fn header(kind: tar::EntryType, mode: u32, size: u64) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_mode(mode);
        h.set_size(size);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(1_700_000_000);
        h
    }
    pub(crate) fn dir(mut self, p: &str) -> Self {
        let mut h = Self::header(tar::EntryType::Directory, 0o755, 0);
        self.0.append_data(&mut h, p, std::io::empty()).unwrap();
        self
    }
    pub(crate) fn file(mut self, p: &str, body: &[u8], mode: u32) -> Self {
        let mut h = Self::header(tar::EntryType::Regular, mode, body.len() as u64);
        self.0.append_data(&mut h, p, body).unwrap();
        self
    }
    pub(crate) fn symlink(mut self, p: &str, target: &str) -> Self {
        let mut h = Self::header(tar::EntryType::Symlink, 0o777, 0);
        self.0.append_link(&mut h, p, target).unwrap();
        self
    }
    pub(crate) fn hardlink(mut self, p: &str, target: &str) -> Self {
        let mut h = Self::header(tar::EntryType::Link, 0o644, 0);
        self.0.append_link(&mut h, p, target).unwrap();
        self
    }
    fn raw_name(mut self, name: &[u8], body: &[u8]) -> Self {
        let mut h = Self::header(tar::EntryType::Regular, 0o644, body.len() as u64);
        h.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
        h.set_cksum();
        self.0.append(&h, body).unwrap();
        self
    }
    pub(crate) fn bytes(self) -> Vec<u8> {
        self.0.into_inner().unwrap()
    }
    /// zstd, as gVisor ships its release tarball.
    pub(crate) fn zst(self) -> Vec<u8> {
        zstd::encode_all(&self.bytes()[..], 1).unwrap()
    }
    pub(crate) fn gz(self) -> Vec<u8> {
        use std::io::Write;
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(&self.bytes()).unwrap();
        e.finish().unwrap()
    }
}

const LAYER: TarMapping = TarMapping {
    strip: None,
    prefix: None,
    whiteouts: true,
    preserve_owner: false,
};

/// A miniature Debian base: merged /usr, absolute and relative links, a hard link.
pub(crate) fn debian_like() -> Tar {
    Tar::new()
        .dir("usr/")
        .dir("usr/bin/")
        .dir("usr/sbin/")
        .dir("etc/")
        .symlink("bin", "usr/bin")
        .symlink("sbin", "usr/sbin")
        .symlink("var/run", "/run")
        .file("usr/bin/perl", b"#!perl", 0o755)
        .hardlink("usr/bin/perl5.40.1", "usr/bin/perl")
        .file("etc/hostname", b"buildkitsandbox\n", 0o644)
        .file("etc/resolv.conf", b"nameserver 8.8.8.8\n", 0o644)
        .file("etc/shadow", b"root:*:", 0o600)
        .file(".dockerenv", b"", 0o644)
}

#[test]
fn resolves_paths_the_way_the_guest_would() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    fs::create_dir_all(r.join("usr/sbin")).unwrap();
    symlink("usr/sbin", r.join("sbin")).unwrap();
    symlink("/usr", r.join("abs")).unwrap();
    symlink("../../../../..", r.join("up")).unwrap();
    symlink("loop", r.join("loop")).unwrap();
    symlink("/etc/passwd", r.join("last")).unwrap();
    let res = |p: &str| resolve_in_root(r, Path::new(p)).unwrap();
    assert_eq!(
        res("sbin/propel-guest-init"),
        r.join("usr/sbin/propel-guest-init")
    );
    assert_eq!(res("/sbin/x"), r.join("usr/sbin/x"));
    assert_eq!(
        res("abs/sbin/x"),
        r.join("usr/sbin/x"),
        "absolute targets restart at the root"
    );
    assert_eq!(
        res("up/etc/x"),
        r.join("etc/x"),
        "`..` never climbs above the root"
    );
    assert_eq!(res("last"), r.join("last"), "the last component is not followed");
    assert_eq!(res("./etc/./x"), r.join("etc/x"));
    let e = resolve_in_root(r, Path::new("loop/x")).unwrap_err();
    assert!(e.to_string().contains("symlink loop"), "{e}");
    let e = resolve_in_root(r, Path::new("../etc")).unwrap_err();
    assert!(e.to_string().contains("unsafe path"), "{e}");
}

#[cfg(unix)]
#[test]
fn applies_a_layer_with_links_and_ownership() {
    let d = tempfile::tempdir().unwrap();
    let n = apply_tar(d.path(), std::io::Cursor::new(debian_like().bytes()), &LAYER).unwrap();
    assert_eq!(n, 13);
    let r = d.path();
    assert_eq!(fs::read_link(r.join("bin")).unwrap(), Path::new("usr/bin"));
    assert_eq!(fs::read_link(r.join("var/run")).unwrap(), Path::new("/run"));
    assert_eq!(mode(&r.join("usr/bin/perl")), 0o755);
    assert_eq!(mode(&r.join("etc/shadow")), 0o600);
    let (a, b) = (
        fs::metadata(r.join("usr/bin/perl")).unwrap(),
        fs::metadata(r.join("usr/bin/perl5.40.1")).unwrap(),
    );
    assert_eq!(a.ino(), b.ino(), "hard link preserved");
    // A later layer replaces a file with a link and a link with a file.
    let l2 = Tar::new()
        .symlink("etc/hostname", "/run/hostname")
        .file("bin", b"not a link any more", 0o644);
    apply_tar(r, std::io::Cursor::new(l2.bytes()), &LAYER).unwrap();
    assert_eq!(
        fs::read_link(r.join("etc/hostname")).unwrap(),
        Path::new("/run/hostname")
    );
    assert!(fs::symlink_metadata(r.join("bin")).unwrap().is_file());
}

#[test]
fn applies_oci_whiteouts() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    apply_tar(
        r,
        std::io::Cursor::new(
            debian_like()
                .file("opt/a/1", b"", 0o644)
                .file("opt/a/2", b"", 0o644)
                .bytes(),
        ),
        &LAYER,
    )
    .unwrap();
    let l2 = Tar::new()
        .file("etc/.wh.shadow", b"", 0o644)
        .file("opt/a/.wh..wh..opq", b"", 0o644)
        .file("opt/a/3", b"", 0o644);
    apply_tar(r, std::io::Cursor::new(l2.bytes()), &LAYER).unwrap();
    assert!(!r.join("etc/shadow").exists());
    assert!(!r.join("opt/a/1").exists() && !r.join("opt/a/2").exists());
    assert!(r.join("opt/a/3").exists());
    assert!(!r.join("etc/.wh.shadow").exists());
    // Without whiteout handling (the JDK) the marker is just a file.
    let plain = TarMapping {
        whiteouts: false,
        ..LAYER
    };
    apply_tar(
        r,
        std::io::Cursor::new(Tar::new().file("x/.wh.y", b"", 0o644).bytes()),
        &plain,
    )
    .unwrap();
    assert!(r.join("x/.wh.y").exists());
}

#[test]
fn refuses_entries_that_escape_the_root() {
    let d = tempfile::tempdir().unwrap();
    let evil = Tar::new().raw_name(b"../escape", b"pwned").bytes();
    let e = apply_tar(d.path(), std::io::Cursor::new(evil), &LAYER).unwrap_err();
    assert!(e.to_string().contains("escapes the root"), "{e}");
    assert!(!d.path().parent().unwrap().join("escape").exists());
    // A link into the host doesn't let a later entry write through it.
    let l = Tar::new()
        .symlink("etc", "/")
        .file("etc/written", b"x", 0o644)
        .bytes();
    let r = d.path().join("r");
    fs::create_dir(&r).unwrap();
    apply_tar(&r, std::io::Cursor::new(l), &LAYER).unwrap();
    assert!(r.join("written").exists(), "followed inside the root");
    let e = apply_tar(
        &r,
        std::io::Cursor::new(Tar::new().hardlink("h", "../x").bytes()),
        &LAYER,
    )
    .unwrap_err();
    assert!(e.to_string().contains("outside the archive root"), "{e}");
}

#[test]
fn maps_a_jdk_tarball_under_opt_jdk() {
    let d = tempfile::tempdir().unwrap();
    let jdk = Tar::new()
        .dir("jdk-25.0.5.1+2/")
        .file("jdk-25.0.5.1+2/bin/java", b"ELF", 0o755)
        .file("jdk-25.0.5.1+2/release", b"JAVA_VERSION=\"25.0.5.1\"", 0o644)
        .hardlink("jdk-25.0.5.1+2/bin/java2", "jdk-25.0.5.1+2/bin/java")
        .file("stray/file", b"", 0o644);
    let m = TarMapping {
        strip: Some("jdk-25.0.5.1+2"),
        prefix: Some(JDK_DIR),
        whiteouts: false,
        preserve_owner: false,
    };
    let n = apply_tar(d.path(), std::io::Cursor::new(jdk.bytes()), &m).unwrap();
    assert_eq!(n, 4, "the top dir lands on opt/jdk; strays are skipped");
    assert_eq!(mode(&d.path().join("opt/jdk")), 0o755);
    assert_eq!(fs::read(d.path().join("opt/jdk/bin/java")).unwrap(), b"ELF");
    assert_eq!(mode(&d.path().join("opt/jdk/bin/java")), 0o755);
    assert!(d.path().join("opt/jdk/bin/java2").exists());
    assert!(!d.path().join("stray").exists());
}

#[test]
fn a_stripped_top_dir_without_a_prefix_is_the_root_itself() {
    let d = tempfile::tempdir().unwrap();
    let t = Tar::new().dir("top/").file("top/a", b"a", 0o644);
    let m = TarMapping {
        strip: Some("top"),
        prefix: None,
        whiteouts: false,
        preserve_owner: false,
    };
    assert_eq!(
        apply_tar(d.path(), std::io::Cursor::new(t.bytes()), &m).unwrap(),
        1
    );
    assert_eq!(fs::read(d.path().join("a")).unwrap(), b"a");
}

pub(crate) fn payload() -> GuestPayload {
    GuestPayload {
        guest_init: b"\x7fELF guest init".to_vec(),
        agent_jar: b"PK\x03\x04 agent".to_vec(),
        flush_jar: b"PK\x03\x04 flush".to_vec(),
        renew_jar: b"PK\x03\x04 renew".to_vec(),
        load_jar: b"PK\x03\x04 load".to_vec(),
    }
}

/// The fonts' zip with the first `n` of [`FONT_FILES`] under `strip`, each its own name as content.
pub(crate) fn fonts_zip(strip: &str, n: usize) -> Vec<u8> {
    let names: Vec<String> = FONT_FILES[..n]
        .iter()
        .map(|(m, _)| format!("{strip}/{m}"))
        .collect();
    let entries: Vec<(&str, &[u8], bool)> = names.iter().map(|n| (n.as_str(), n.as_bytes(), true)).collect();
    crate::jar::tests::zip(&entries)
}

#[test]
fn installs_the_fonts_and_their_licence() {
    let d = tempfile::tempdir().unwrap();
    let zip = d.path().join("fonts.zip");
    let root = d.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(&zip, fonts_zip("dv", FONT_FILES.len())).unwrap();
    install_fonts(&root, &zip, "dv", false).unwrap();
    let sans = root.join(FONT_DIR).join("DejaVuSans.ttf");
    assert_eq!(fs::read(&sans).unwrap(), b"dv/ttf/DejaVuSans.ttf");
    assert_eq!(mode(&sans), 0o644);
    assert!(root.join("usr/share/doc/fonts-dejavu/LICENSE").is_file());

    // A zip of something else, one without a file, and no zip at all.
    let e = install_fonts(&root, &zip, "other", false).unwrap_err();
    assert!(e.to_string().contains("has no other/ttf/DejaVuSans.ttf"), "{e}");
    fs::write(&zip, fonts_zip("dv", FONT_FILES.len() - 1)).unwrap();
    let e = install_fonts(&root, &zip, "dv", false).unwrap_err();
    assert!(e.to_string().contains("has no dv/LICENSE"), "{e}");
    fs::write(&zip, b"nothing of the kind").unwrap();
    let e = install_fonts(&root, &zip, "dv", false).unwrap_err();
    assert!(e.to_string().contains("not a zip file"), "{e}");
}

/// What the JVM is told about the fonts must be what the image has: a name without its file is
/// `No physical fonts found`, an `Error` in the plugin that draws.
#[test]
fn the_jvms_font_configuration_names_fonts_that_are_there() {
    let file = ROOTFS_FILES
        .iter()
        .find(|f| f.path.ends_with("fontconfig.properties"))
        .unwrap();
    assert!(file.path.starts_with(&format!("{JDK_DIR}/conf/fonts/")));
    let mut files = std::collections::BTreeMap::new();
    let mut faces = std::collections::BTreeSet::new();
    let mut styles = 0;
    for line in std::str::from_utf8(file.bytes).unwrap().lines() {
        let Some((key, value)) = line.split_once('=').filter(|_| !line.starts_with('#')) else {
            continue;
        };
        if let Some(face) = key.strip_prefix("filename.") {
            files.insert(face.replace('_', " "), value.to_owned());
        } else if key.ends_with(".latin-1") {
            styles += 1;
            faces.insert(value.to_owned());
        }
    }
    assert_eq!(styles, 5 * 4, "five logical fonts in four styles");
    assert_eq!(faces, files.keys().cloned().collect());
    let installed: std::collections::BTreeSet<String> = FONT_FILES
        .iter()
        .filter_map(|(m, dir)| Some(format!("/{dir}/{}", m.strip_prefix("ttf/")?)))
        .collect();
    assert_eq!(
        files.into_values().collect::<std::collections::BTreeSet<_>>(),
        installed
    );
}

#[test]
fn overlays_the_payload() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    apply_tar(r, std::io::Cursor::new(debian_like().bytes()), &LAYER).unwrap();
    overlay_payload(r, &payload(), false).unwrap();
    // Through Debian's `sbin -> usr/sbin`.
    assert_eq!(
        fs::read(r.join("usr/sbin/propel-guest-init")).unwrap(),
        payload().guest_init
    );
    assert_eq!(mode(&r.join("usr/sbin/propel-guest-init")), 0o755);
    assert_eq!(fs::read(r.join(AGENT_PATH)).unwrap(), payload().agent_jar);
    assert_eq!(fs::read(r.join(FLUSH_PATH)).unwrap(), payload().flush_jar);
    assert_eq!(mode(&r.join(FLUSH_PATH)), 0o644);
    assert_eq!(fs::read(r.join(RENEW_PATH)).unwrap(), payload().renew_jar);
    assert_eq!(mode(&r.join(RENEW_PATH)), 0o644);
    assert_eq!(fs::read(r.join(LOAD_PATH)).unwrap(), payload().load_jar);
    assert_eq!(mode(&r.join("opt/propel")), 0o755);
    assert_eq!(
        fs::read_to_string(r.join("etc/hostname")).unwrap(),
        "propel-guest\n"
    );
    assert_eq!(
        fs::read_link(r.join("etc/resolv.conf")).unwrap(),
        Path::new(RESOLV_TARGET)
    );
    assert_eq!(
        fs::read_link(r.join("etc/hosts")).unwrap(),
        Path::new("/run/hosts")
    );
    for (dir, m) in MOUNT_POINTS {
        assert_eq!(mode(&r.join(dir)), *m, "{dir}");
    }
    assert!(!r.join(".dockerenv").exists());
    // Idempotent.
    overlay_payload(r, &payload(), false).unwrap();
}

#[test]
fn rootfs_files_carry_the_proven_guest_config() {
    let get = |p: &str| ROOTFS_FILES.iter().find(|f| f.path == p).unwrap();
    // /etc/hosts is the guest init's (a link into /run), with the same mandatory entries.
    assert!(ROOTFS_FILES.iter().all(|f| f.path != "etc/hosts"));
    assert_eq!(
        propel_proto::guest::HOSTS_BASE,
        "127.0.0.1 localhost\n127.0.1.1 propel-guest\n::1 localhost\n"
    );
    assert_eq!(
        std::str::from_utf8(get("etc/hostname").bytes).unwrap(),
        "propel-guest\n"
    );
    assert_eq!(
        std::str::from_utf8(get("opt/propel/java.security.override").bytes).unwrap(),
        "networkaddress.cache.ttl=0\nnetworkaddress.cache.negative.ttl=0\n"
    );
    assert!(ROOTFS_FILES.iter().all(|f| f.mode == 0o644));
}

#[test]
fn sizing_and_uuid() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("a"), vec![0u8; 5000]).unwrap();
    fs::write(d.path().join("b"), b"").unwrap();
    fs::create_dir(d.path().join("c")).unwrap();
    // root dir + c + a (2 blocks) + b (1 block).
    assert_eq!(tree_bytes(d.path()).unwrap(), 4096 * 5);
    assert!(tree_bytes(&d.path().join("missing")).is_err());
    assert_eq!(image_mib(0), HEADROOM_MIB);
    assert_eq!(image_mib((1 << 20) + 1), 2 + HEADROOM_MIB);

    let h = Digest::of(b"assets");
    let u = uuid_for(&h);
    assert_eq!(u.len(), 36);
    assert_eq!(u, uuid_for(&h), "stable");
    assert_ne!(u, uuid_for(&Digest::of(b"other")));
    assert_eq!(&u[14..15], "8", "version 8");
    assert!("89ab".contains(&u[19..20]), "RFC 4122 variant");
    let args = crate::tool::mke2fs_args(
        &mke2fs_options(&h),
        Path::new("/b/root"),
        Path::new("/r/x.ext4"),
        612,
    );
    assert_eq!(args[..8], *MKE2FS_FLAGS);
    assert_eq!(args[8..10], ["-U", &u]);
    assert!(args.contains(&format!("root_owner=0:0,hash_seed={u}")));
    assert_eq!(args[args.len() - 3..], ["/b/root", "/r/x.ext4", "612M"]);
}

/// `mke2fs -d` for real where e2fsprogs exists (Linux CI): the image carries the payload.
#[test]
fn mke2fs_packs_the_tree() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("root");
    fs::create_dir(&root).unwrap();
    apply_tar(&root, std::io::Cursor::new(debian_like().bytes()), &LAYER).unwrap();
    overlay_payload(&root, &payload(), false).unwrap();
    let img = d.path().join("rootfs.ext4");
    let h = Digest::of(b"assets");
    if crate::tool::e2fsprogs("mke2fs").is_err() {
        let e = mke2fs(&root, &img, &h).unwrap_err();
        assert_eq!(e.exit_code(), 8);
        assert!(e.to_string().contains("install e2fsprogs"), "{e}");
        return;
    }
    let mib = mke2fs(&root, &img, &h).unwrap();
    assert_eq!(fs::metadata(&img).unwrap().len(), mib << 20);
    let debugfs = crate::tool::e2fsprogs("debugfs").unwrap_or_default();
    if debugfs.is_file() {
        let out = Command::new(&debugfs)
            .args(["-R", "cat /etc/hostname"])
            .arg(&img)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "propel-guest\n");
        let out = Command::new(&debugfs)
            .args(["-R", "stat /usr/sbin/propel-guest-init"])
            .arg(&img)
            .output()
            .unwrap();
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(s.contains("Mode:  0755") || s.contains("Mode: 0755"), "{s}");
    }
    // A failing mke2fs reports its stderr.
    let e = mke2fs(&root, Path::new("/proc/no/such/dir/x.ext4"), &h).unwrap_err();
    assert!(e.to_string().contains("failed (exit status: 1): mke2fs:"), "{e}");
}

#[cfg(unix)]
/// A layer's symlink where a mount point belongs is replaced by a real directory: chmod-ing it
/// would follow the link out of the build root.
#[test]
fn mount_points_never_follow_a_layers_symlink() {
    let d = tempfile::tempdir().unwrap();
    let outside = d.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
    let root = d.path().join("root");
    fs::create_dir(&root).unwrap();
    symlink(&outside, root.join("tmp")).unwrap();
    fs::write(root.join("run"), b"a file").unwrap();
    overlay_payload(&root, &payload(), false).unwrap();
    for (dir, want) in [("tmp", 0o1777), ("run", 0o755)] {
        let m = fs::symlink_metadata(root.join(dir)).unwrap();
        assert!(m.is_dir(), "{dir}");
        assert_eq!(mode(&root.join(dir)), want, "{dir}");
    }
    assert_eq!(mode(&outside), 0o700, "the link target is untouched");
}
