use super::*;
use crate::assets::download::tests::{Fake, Reply, http, ok, slept, status};
use crate::assets::rootfs::tests::{Tar, debian_like, fonts_zip, payload};
use crate::assets::{
    AssetLock, E2fsprogsAsset, FileAsset, FirecrackerAsset, FontsAsset, GuestPayload, JdkAsset, Layer,
    NoProgress, RegistrySource,
};
use crate::digest::{Digest, Sha256Hex};
use crate::manifest::Arch;
use std::cell::{Cell, RefCell};

thread_local! {
    static PACKS: Cell<u32> = const { Cell::new(0) };
    static TREE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Stands in for `mke2fs -d`: records the staged tree and writes a small image.
fn record_pack(tree: &Path, img: &Path, _h: &Digest) -> crate::Result<u64> {
    PACKS.with(|c| c.set(c.get() + 1));
    let mut files = Vec::new();
    let mut stack = vec![tree.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let rel = e.path().strip_prefix(tree).unwrap().display().to_string();
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            }
            files.push(rel);
        }
    }
    files.sort();
    fs::write(img, files.join("\n")).unwrap();
    TREE.with(|t| *t.borrow_mut() = files);
    Ok(1)
}

fn failing_pack(_t: &Path, _i: &Path, _h: &Digest) -> crate::Result<u64> {
    Err(PropelError::Internal("mke2fs failed (exit 1): no space".into()))
}

const FC_BIN: &[u8] = b"\x7fELF firecracker";
const KERNEL: &[u8] = b"\x7fELF vmlinux";
const FC_URL: &str = "https://example.com/fc.tgz";
const KERNEL_URL: &str = "https://example.com/vmlinux";
const JDK_URL: &str = "https://example.com/jdk.tgz";
const FONTS_URL: &str = "https://example.com/fonts.zip";

struct Fixture {
    plan: AssetPlan,
    routes: Vec<(String, Vec<Reply>)>,
}

fn fixture(p: GuestPayload) -> Fixture {
    let fc_tgz = Tar::new()
        .file("release-v1.18.0-x86_64/firecracker-v1.18.0-x86_64", FC_BIN, 0o755)
        .gz();
    let jdk_tgz = Tar::new()
        .dir("jdk-25.0.5.1+2/")
        .file("jdk-25.0.5.1+2/bin/java", b"java", 0o755)
        .file("jdk-25.0.5.1+2/bin/jcmd", b"jcmd", 0o755)
        .gz();
    let fonts = fonts_zip("fonts-1", rootfs::FONT_FILES.len());
    let layer = debian_like().gz();
    let mut plan = AssetPlan::new(&AssetLock::embedded(), Arch::X86_64, p);
    plan.firecracker = FirecrackerAsset {
        url: FC_URL.into(),
        sha256: Sha256Hex::of(&fc_tgz),
        member: "release-v1.18.0-x86_64/firecracker-v1.18.0-x86_64".into(),
        binary_sha256: Sha256Hex::of(FC_BIN),
    };
    plan.kernel = FileAsset {
        url: KERNEL_URL.into(),
        sha256: Sha256Hex::of(KERNEL),
    };
    plan.jdk = JdkAsset {
        url: JDK_URL.into(),
        sha256: Sha256Hex::of(&jdk_tgz),
        strip: "jdk-25.0.5.1+2".into(),
    };
    plan.fonts = FontsAsset {
        version: "1".into(),
        url: FONTS_URL.into(),
        sha256: Sha256Hex::of(&fonts),
        strip: "fonts-1".into(),
    };
    let digest = Digest::of(&layer);
    plan.base.layers = vec![Layer {
        digest,
        size: layer.len() as u64,
        media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
    }];
    plan.sources = vec![RegistrySource {
        registry: "https://registry.example.com".into(),
        repository: "library/debian".into(),
    }];
    let blob = format!("https://registry.example.com/v2/library/debian/blobs/{digest}");
    Fixture {
        plan,
        routes: vec![
            (FC_URL.into(), vec![ok(&fc_tgz)]),
            (KERNEL_URL.into(), vec![ok(KERNEL)]),
            (JDK_URL.into(), vec![ok(&jdk_tgz)]),
            (FONTS_URL.into(), vec![ok(&fonts)]),
            (blob, vec![ok(&layer)]),
        ],
    }
}

fn provider(t: Arc<Fake>) -> LocalBuildProvider {
    LocalBuildProvider {
        http: http(t),
        preserve_owner: false,
        pack: record_pack,
        e2fsprogs: || None,
    }
}

#[cfg(unix)]
#[test]
fn installs_everything_then_a_second_run_downloads_nothing() {
    let fx = fixture(payload());
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    PACKS.with(|c| c.set(0));
    let p = provider(t.clone());
    assert_eq!(p.kind(), ProviderKind::LocalBuild);

    let (rt, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(stats.downloads, 5);
    assert_eq!(stats.cached, 0);
    assert!(stats.bytes > 0);
    assert_eq!(rt.assets_hash, fx.plan.assets_hash());
    assert_eq!(
        rt.firecracker.as_ref().unwrap().path,
        d.path().join("runtime/firecracker/v1.18.0-x86_64/firecracker")
    );
    assert_eq!(rt.firecracker.as_ref().unwrap().sha256, Sha256Hex::of(FC_BIN));
    assert_eq!(
        rt.kernel.as_ref().unwrap().path,
        d.path().join("runtime/kernel/vmlinux-6.1.155-x86_64")
    );
    assert_eq!(rt.kernel.as_ref().unwrap().sha256, Sha256Hex::of(KERNEL));
    assert_eq!(rt.rootfs.path, store.rootfs(&rt.assets_hash));
    use std::os::unix::fs::PermissionsExt;
    let m = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(m(&rt.firecracker.as_ref().unwrap().path), 0o755);
    assert_eq!(m(&rt.kernel.as_ref().unwrap().path), 0o444);
    assert_eq!(m(&rt.rootfs.path), 0o444);
    assert_eq!(PACKS.with(Cell::get), 1);
    let tree = TREE.with(|t| t.borrow().clone());
    for want in [
        "usr/sbin/propel-guest-init",
        "opt/jdk/bin/java",
        "opt/jdk/bin/jcmd",
        "opt/jdk/conf/fonts/fontconfig.properties",
        "usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "usr/share/doc/fonts-dejavu/LICENSE",
        "opt/propel/propel-guard-agent.jar",
        "opt/propel/propel-flush.jar",
        "opt/propel/propel-renew-agent.jar",
        "opt/propel/propel-load-agent.jar",
        "opt/propel/java.security.override",
        "etc/hosts",
        "etc/resolv.conf",
        "srv/paper",
        "srv/server",
    ] {
        assert!(tree.iter().any(|f| f == want), "{want} missing from {tree:?}");
    }
    assert!(!tree.iter().any(|f| f == ".dockerenv"));
    assert!(!store.build_dir().exists(), "scratch is removed");
    let requests = t.urls().len();
    assert_eq!(requests, 5);

    // Second run: everything is already installed — no inputs needed, no rebuild.
    let (rt2, stats2) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(rt2, rt);
    assert_eq!((stats2.downloads, stats2.bytes, stats2.cached), (0, 0, 0));
    assert_eq!(t.urls().len(), requests);
    assert_eq!(PACKS.with(Cell::get), 1);

    // The kernel is a hard link to its verified download: installing it copied nothing.
    use std::os::unix::fs::MetadataExt;
    let ino = |p: &Path| fs::metadata(p).unwrap().ino();
    assert_eq!(
        ino(&rt.kernel.as_ref().unwrap().path),
        ino(&store.dl(&fx.plan.kernel.sha256))
    );

    // Only the rootfs gone: only its inputs are needed, all from the download cache.
    fs::remove_file(&rt.rootfs.path).unwrap();
    let (_, stats3) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((stats3.downloads, stats3.cached), (0, 3));
    assert_eq!(PACKS.with(Cell::get), 2);
}

#[test]
fn leftovers_of_crashed_runs_are_swept() {
    let fx = fixture(payload());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let packing = store.runtime.join("rootfs/.tmp-123-456.ext4");
    let scratch = store.build_dir().join("123-456/root/etc");
    fs::create_dir_all(packing.parent().unwrap()).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::write(&packing, b"half an image").unwrap();
    provider(Fake::with(fx.routes.clone()))
        .ensure(&fx.plan, &store, &NoProgress)
        .unwrap();
    assert!(!packing.exists());
    assert!(!store.build_dir().exists());
}

#[test]
fn a_corrupted_cache_entry_is_downloaded_again() {
    let fx = fixture(payload());
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = provider(t.clone());
    let (rt, _) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    for f in [
        &rt.firecracker.as_ref().unwrap().path,
        &rt.kernel.as_ref().unwrap().path,
        &rt.rootfs.path,
    ] {
        fs::remove_file(f).unwrap();
    }
    let layer_dl = store.dl(&fx.plan.base.layers[0].digest.into());
    fs::remove_file(&layer_dl).unwrap();
    fs::write(&layer_dl, b"bit rot").unwrap();
    fs::remove_file(store.dl(&fx.plan.kernel.sha256)).unwrap();
    fs::write(store.dl(&fx.plan.kernel.sha256), b"bit rot").unwrap();
    let (rt2, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(
        (stats.downloads, stats.cached),
        (2, 3),
        "kernel + layer again; fc + jdk + fonts cached"
    );
    assert_eq!(rt2, rt);
    assert_eq!(fs::read(&rt.kernel.as_ref().unwrap().path).unwrap(), KERNEL);
}

#[test]
fn a_refused_re_pin_leaves_the_installed_assets_alone() {
    let fx = fixture(payload());
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = provider(t);
    let (rt, _) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    let wrong = Sha256Hex::of(b"not what upstream serves");
    let mut kernel = fx.plan.clone();
    kernel.kernel.sha256 = wrong;
    let mut fc = fx.plan.clone();
    fc.firecracker.binary_sha256 = wrong;
    for re_pinned in [kernel, fc] {
        let e = p.ensure(&re_pinned, &store, &NoProgress).unwrap_err();
        assert_eq!(e.exit_code(), 10, "{e}");
        assert_eq!(fs::read(&rt.kernel.as_ref().unwrap().path).unwrap(), KERNEL);
        assert_eq!(fs::read(&rt.firecracker.as_ref().unwrap().path).unwrap(), FC_BIN);
    }
    let (rt2, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(rt2, rt);
    assert_eq!(stats.downloads, 0, "the original install is intact");
}

#[test]
fn a_tampered_download_fails_with_exit_10_and_installs_nothing() {
    let mut fx = fixture(payload());
    fx.routes[1] = (KERNEL_URL.into(), vec![ok(b"tampered kernel")]);
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let e = provider(Fake::with(fx.routes))
        .ensure(&fx.plan, &store, &NoProgress)
        .unwrap_err();
    assert_eq!(e.exit_code(), 10);
    assert!(e.to_string().contains("sha256 mismatch"), "{e}");
    assert!(!store.kernel("6.1.155", Arch::X86_64).exists());
    assert!(!store.rootfs(&fx.plan.assets_hash()).exists());
    assert!(!store.dl(&fx.plan.kernel.sha256).exists());
}

#[test]
fn refuses_a_dev_build_before_touching_anything() {
    let fx = fixture(GuestPayload {
        guest_init: vec![],
        ..payload()
    });
    let t = Fake::with(vec![]);
    let d = tempfile::tempdir().unwrap();
    let e = provider(t.clone())
        .ensure(&fx.plan, &AssetStore::new(d.path()), &NoProgress)
        .unwrap_err();
    assert_eq!(e.exit_code(), 8);
    assert_eq!(
        e.to_string(),
        "environment unsupported: dev build without guest init; use `cargo xtask dist`"
    );
    assert!(t.urls().is_empty());
    assert!(!d.path().join("runtime").exists());
}

#[test]
fn a_failed_pack_leaves_no_image_or_scratch() {
    let fx = fixture(payload());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = LocalBuildProvider {
        pack: failing_pack,
        ..provider(Fake::with(fx.routes.clone()))
    };
    let e = p.ensure(&fx.plan, &store, &NoProgress).unwrap_err();
    assert!(e.to_string().contains("no space"), "{e}");
    assert!(!store.rootfs(&fx.plan.assets_hash()).exists());
    assert!(!store.build_dir().exists());
    let leftovers: Vec<_> = fs::read_dir(store.runtime.join("rootfs")).unwrap().collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn a_jdk_without_java_is_rejected() {
    let mut fx = fixture(payload());
    let bad = Tar::new().file("jdk-25.0.5.1+2/README", b"", 0o644).gz();
    fx.plan.jdk.sha256 = Sha256Hex::of(&bad);
    fx.routes[2] = (JDK_URL.into(), vec![ok(&bad)]);
    let d = tempfile::tempdir().unwrap();
    let e = provider(Fake::with(fx.routes))
        .ensure(&fx.plan, &AssetStore::new(d.path()), &NoProgress)
        .unwrap_err();
    assert!(e.to_string().contains("has no jdk-25.0.5.1+2/bin/java"), "{e}");
}

#[cfg(unix)]
#[test]
fn extract_member_checks_presence_and_digest() {
    let d = tempfile::tempdir().unwrap();
    let tgz = d.path().join("fc.tgz");
    fs::write(&tgz, Tar::new().file("a/fc", FC_BIN, 0o755).gz()).unwrap();
    let dst = d.path().join("out/fc");
    let bin = |sha: Sha256Hex| Expected {
        sha256: sha,
        size: None,
        mode: 0o755,
    };
    let e = extract_member(&tgz, FC_URL, "a/missing", &dst, &bin(Sha256Hex::of(FC_BIN))).unwrap_err();
    assert!(e.to_string().contains("has no member a/missing"), "{e}");
    // The tarball verified but its binary doesn't: the pinned bytes didn't arrive (exit 10).
    let e = extract_member(&tgz, FC_URL, "a/fc", &dst, &bin(Sha256Hex::of(b"other"))).unwrap_err();
    assert_eq!(e.exit_code(), 10);
    assert!(
        e.to_string()
            .contains(&format!("download of {FC_URL} failed: a/fc: sha256 mismatch")),
        "{e}"
    );
    assert!(!dst.exists() && !dst.with_extension("partial").exists());
    extract_member(&tgz, FC_URL, "a/fc", &dst, &bin(Sha256Hex::of(FC_BIN))).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), FC_BIN);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o755);
    let e = extract_member(
        &d.path().join("nope.tgz"),
        FC_URL,
        "a/fc",
        &dst,
        &bin(Sha256Hex::of(FC_BIN)),
    );
    assert!(e.is_err());
    // A corrupt archive is a local read error, not a download failure.
    let truncated = d.path().join("bad.tgz");
    let gz = Tar::new().file("a/fc", &vec![7u8; 1 << 16], 0o755).gz();
    fs::write(&truncated, &gz[..gz.len() / 2]).unwrap();
    let e = extract_member(&truncated, FC_URL, "a/fc", &dst, &bin(Sha256Hex::of(FC_BIN))).unwrap_err();
    assert_eq!(e.exit_code(), 1, "{e}");
}

#[cfg(unix)]
#[test]
fn install_verified_links_and_replaces() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    fs::write(&src, KERNEL).unwrap();
    let dst = d.path().join("k/vmlinux");
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    fs::write(&dst, b"stale").unwrap();
    install_verified(&src, &dst, 0o444).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), KERNEL);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o444);
    let names: Vec<_> = fs::read_dir(dst.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(names, ["vmlinux"]);
    assert!(install_verified(&d.path().join("missing"), &dst, 0o444).is_err());
    assert_eq!(
        fs::read(&dst).unwrap(),
        KERNEL,
        "a failed install keeps the old file"
    );
}

#[test]
fn concurrent_installs_serialise_on_the_lock() {
    let fx = fixture(payload());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    fs::create_dir_all(&store.runtime).unwrap();
    let first = install_lock(&store).unwrap();
    let s2 = store.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let h = std::thread::spawn(move || {
        let _second = install_lock(&s2).unwrap();
        tx.send(()).unwrap();
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(200)).is_err(),
        "blocked while held"
    );
    drop(first);
    rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    h.join().unwrap();
    let _ = fx;
}

#[test]
fn new_uses_mke2fs_and_the_euid() {
    let p = LocalBuildProvider::new(Fake::with(vec![]));
    assert!(std::ptr::fn_addr_eq(p.pack, rootfs::mke2fs as Pack));
    assert_eq!(p.preserve_owner, crate::is_root());
}

const RUNSC_BIN: &[u8] = b"\x7fELF runsc";
const GVISOR_URL: &str = "https://example.com/gvisor.tar.zstd";

fn gvisor_tar() -> Vec<u8> {
    Tar::new()
        .file("./runsc", RUNSC_BIN, 0o755)
        .dir("gvisor-bin/")
        .file("gvisor-bin/gvisor_sentry", b"sentry", 0o700)
        .file("gvisor-bin/gvisor_gofer", b"gofer", 0o755)
        .file("gvisor-bin/nested/x", b"ignored", 0o755)
        .symlink("gvisor-bin/link", "gvisor_sentry")
        .file("README", b"ignored", 0o644)
        .zst()
}

/// The fixture's plan for the gVisor backend: the gVisor tarball instead of Firecracker and
/// the kernel (whose routes stay, never requested).
fn gvisor_fixture() -> Fixture {
    let mut fx = fixture(payload());
    let tar = gvisor_tar();
    fx.plan.backend = propel_proto::api::BackendId::Gvisor;
    fx.plan.gvisor = Some((
        "release-1".into(),
        crate::assets::GvisorAsset {
            url: GVISOR_URL.into(),
            sha256: Sha256Hex::of(&tar),
            binary_sha256: Sha256Hex::of(RUNSC_BIN),
        },
    ));
    fx.routes.push((GVISOR_URL.into(), vec![ok(&tar)]));
    fx
}

#[cfg(unix)]
#[test]
fn a_gvisor_install_brings_runsc_its_sidecars_and_the_rootfs_only() {
    use crate::assets::installed::InstalledAssets;
    use propel_proto::api::BackendId;
    use std::os::unix::fs::PermissionsExt;
    let fx = gvisor_fixture();
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = provider(t.clone());
    let (rt, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    // gVisor, the JDK, the fonts and the layer: no Firecracker, no kernel.
    assert_eq!((stats.downloads, stats.cached), (4, 0));
    assert!(
        !t.urls().iter().any(|u| u == FC_URL || u == KERNEL_URL),
        "{:?}",
        t.urls()
    );
    assert_eq!((rt.firecracker.as_ref(), rt.kernel.as_ref()), (None, None));
    let runsc = rt.runsc.clone().unwrap();
    assert_eq!(runsc.path, store.runsc("release-1", Arch::X86_64));
    assert_eq!(runsc.sha256, Sha256Hex::of(RUNSC_BIN));
    let m = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(m(&runsc.path), 0o755);
    let bin = store.gvisor_dir("release-1", Arch::X86_64).join("gvisor-bin");
    assert_eq!(fs::read(bin.join("gvisor_sentry")).unwrap(), b"sentry");
    assert_eq!(m(&bin.join("gvisor_sentry")), 0o755, "every sidecar executable");
    let mut names: Vec<String> = fs::read_dir(&bin)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["gvisor_gofer", "gvisor_sentry"], "plain files only");
    assert!(
        !store
            .gvisor_dir("release-1", Arch::X86_64)
            .join("README")
            .exists()
    );
    // Recorded under its own lock, beside a Firecracker install's.
    assert!(store.installed_lock_for(BackendId::Gvisor).is_file());
    assert_eq!(InstalledAssets::read(&store), None);
    let back = InstalledAssets::read_for(&store, BackendId::Gvisor).unwrap();
    assert_eq!(back.backend, BackendId::Gvisor);
    assert_eq!(back.runtime(), rt);
    assert_eq!(back.mismatch(&fx.plan), None);
    assert_eq!(back.firecracker_path(), PathBuf::new());
    assert_eq!(back.kernel_path(), PathBuf::new());
    // A second run downloads nothing.
    let (rt2, stats2) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((rt2, stats2.downloads, stats2.cached), (rt, 0, 0));
    // runsc gone: the record says so, and the next run fetches only gVisor again (cached).
    fs::remove_file(&runsc.path).unwrap();
    assert!(
        back.mismatch(&fx.plan).unwrap().contains("runsc"),
        "{:?}",
        back.mismatch(&fx.plan)
    );
    let (_, stats3) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((stats3.downloads, stats3.cached), (0, 1));
    assert!(runsc.path.is_file());
    // A record without runsc doesn't satisfy a gVisor plan; one without Firecracker, not a
    // Firecracker plan.
    let no_runsc = InstalledAssets {
        runsc: None,
        ..back.clone()
    };
    assert_eq!(
        no_runsc.mismatch(&fx.plan).as_deref(),
        Some("no runsc is recorded")
    );
    let mut fc_plan = fx.plan.clone();
    fc_plan.backend = BackendId::Firecracker;
    fc_plan.gvisor = None;
    let as_fc = InstalledAssets {
        assets_hash: fc_plan.assets_hash(),
        ..back
    };
    assert_eq!(
        as_fc.mismatch(&fc_plan).as_deref(),
        Some("no firecracker is recorded")
    );
}

#[test]
fn install_gvisor_verifies_runsc_and_leaves_nothing_on_failure() {
    let d = tempfile::tempdir().unwrap();
    let tar = d.path().join("g.tar.zstd");
    let dir = d.path().join("gvisor/release-1-x86_64");
    let left = || {
        let mut v: Vec<String> = fs::read_dir(d.path().join("gvisor"))
            .map(|r| r.map(|e| e.unwrap().file_name().into_string().unwrap()).collect())
            .unwrap_or_default();
        v.sort();
        v
    };
    // A runsc that isn't the pinned one: download_failed, nothing installed.
    fs::write(&tar, gvisor_tar()).unwrap();
    let e = install_gvisor(&tar, GVISOR_URL, Sha256Hex::of(b"other"), &dir).unwrap_err();
    assert_eq!(e.exit_code(), 10, "{e}");
    assert!(
        e.to_string().contains(GVISOR_URL) && e.to_string().contains("runsc"),
        "{e}"
    );
    assert!(left().is_empty(), "{:?}", left());
    // No runsc in it.
    fs::write(&tar, Tar::new().file("gvisor-bin/x", b"x", 0o755).zst()).unwrap();
    let e = install_gvisor(&tar, GVISOR_URL, Sha256Hex::of(RUNSC_BIN), &dir).unwrap_err();
    assert!(e.to_string().contains("the tarball has no runsc"), "{e}");
    assert!(left().is_empty());
    // Not zstd at all.
    fs::write(&tar, b"not zstd").unwrap();
    assert!(install_gvisor(&tar, GVISOR_URL, Sha256Hex::of(RUNSC_BIN), &dir).is_err());
    assert!(left().is_empty());
    // Missing.
    let e = install_gvisor(&d.path().join("nope"), GVISOR_URL, Sha256Hex::of(RUNSC_BIN), &dir).unwrap_err();
    assert!(e.to_string().contains("nope"), "{e}");
    // A good one replaces what was there, whole.
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("stale"), b"x").unwrap();
    fs::write(&tar, gvisor_tar()).unwrap();
    install_gvisor(&tar, GVISOR_URL, Sha256Hex::of(RUNSC_BIN), &dir).unwrap();
    assert_eq!(fs::read(dir.join("runsc")).unwrap(), RUNSC_BIN);
    assert!(!dir.join("stale").exists());
    assert_eq!(left(), ["release-1-x86_64"]);
}

const E2FSPROGS_URL: &str = "https://example.com/e2fsprogs.tar.gz";

/// An archive as `third_party/e2fsprogs/build.sh` makes it, its programs saying `body`.
fn e2fsprogs_tar(top: &str, body: &str) -> Vec<u8> {
    crate::tool::E2FSPROGS
        .iter()
        .fold(Tar::new().dir(&format!("{top}/")), |t, name| {
            t.file(
                &format!("{top}/{name}"),
                format!("{body} {name}").as_bytes(),
                0o755,
            )
        })
        .file(&format!("{top}/NOTICE"), b"GPL", 0o644)
        .gz()
}

fn e2fsprogs_pin(version: &str, tar: &[u8]) -> E2fsprogsAsset {
    E2fsprogsAsset {
        version: version.into(),
        url: E2FSPROGS_URL.into(),
        sha256: Sha256Hex::of(tar),
        strip: format!("e2fsprogs-{version}"),
    }
}

/// The fixture's plan for macOS' own VMs; the archive's reply is `reply`, or the archive.
fn hvf_fixture(reply: Option<Reply>) -> Fixture {
    let mut fx = fixture(payload());
    let tar = e2fsprogs_tar("e2fsprogs-1.0-1", "old");
    fx.plan.backend = BackendId::Hvf;
    fx.plan.e2fsprogs = Some(e2fsprogs_pin("1.0-1", &tar));
    fx.routes
        .push((E2FSPROGS_URL.into(), vec![reply.unwrap_or_else(|| ok(&tar))]));
    fx
}

/// The steps it was told.
#[derive(Default)]
struct Steps(RefCell<Vec<String>>);
impl Progress for Steps {
    fn step(&self, msg: &str) {
        self.0.borrow_mut().push(msg.to_owned());
    }
}

/// What the provider recorded.
fn record(store: &AssetStore) -> InstalledAssets {
    InstalledAssets::read_for(store, BackendId::Hvf).unwrap()
}

/// What `current` is a link to.
fn current_of(store: &AssetStore) -> PathBuf {
    let current = store.current_e2fsprogs();
    current.with_file_name(fs::read_link(&current).unwrap())
}

#[test]
fn a_mac_gets_its_own_e2fsprogs_and_newer_ones_in_their_place() {
    use std::os::unix::fs::PermissionsExt;
    let mut fx = hvf_fixture(None);
    let t = Fake::with(fx.routes.clone());
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let p = provider(t.clone());
    let (rt, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    // The programs, the kernel, the JDK, the fonts and the layer.
    assert_eq!((stats.downloads, stats.cached), (5, 0));
    assert_eq!(t.urls()[0], E2FSPROGS_URL, "the rootfs is packed with them");
    let current = store.current_e2fsprogs();
    let own = rt.e2fsprogs.clone().unwrap();
    assert_eq!((own.version.as_str(), &own.missing), ("1.0-1", &None));
    let paths: Vec<_> = own.programs.iter().map(|f| f.path.clone()).collect();
    assert_eq!(paths, crate::tool::E2FSPROGS.map(|n| current.join(n)));
    assert_eq!(fs::read(current.join("e2fsck")).unwrap(), b"old e2fsck");
    let mode = fs::metadata(current.join("e2fsck")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    let dir = store.e2fsprogs(fx.plan.e2fsprogs.as_ref().unwrap());
    let name = dir.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("1.0-1-") && name.len() == "1.0-1-".len() + 12,
        "{name}"
    );
    assert!(dir.join("NOTICE").is_file(), "their licence");
    assert_eq!(current_of(&store), dir);
    assert!(!store.build_dir().exists(), "scratch is removed");
    let rec = record(&store);
    assert_eq!((rec.mismatch(&fx.plan), rec.outdated(&fx.plan)), (None, false));
    assert_eq!(rec.runtime(), rt);
    // Again: nothing to do.
    let (rt2, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((&rt2, stats), (&rt, DownloadStats::default()));

    // The record of a build that had none: this one's are installed by themselves.
    let old = InstalledAssets {
        e2fsprogs: None,
        ..rec.clone()
    };
    assert_eq!(
        old.mismatch(&fx.plan).as_deref(),
        Some("no e2fsprogs are recorded")
    );
    assert!(old.outdated(&fx.plan));

    // One changed, one gone: found, and put right from the cache.
    fs::write(current.join("e2fsck"), "bad e2fsck").unwrap();
    assert_eq!(
        rec.mismatch(&fx.plan),
        None,
        "of the same size: only a forced run looks"
    );
    let (_, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((stats.downloads, stats.cached), (0, 1));
    assert_eq!(fs::read(current.join("e2fsck")).unwrap(), b"old e2fsck");
    // Whole ones are never replaced, whatever is recorded: another daemon may run them.
    use std::os::unix::fs::MetadataExt;
    let ino = || fs::metadata(&dir).unwrap().ino();
    let before = ino();
    fs::remove_file(store.installed_lock_for(BackendId::Hvf)).unwrap();
    fs::remove_file(&current).unwrap();
    let (_, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((stats.downloads, stats.cached, ino()), (0, 0, before));
    assert_eq!((record(&store), current_of(&store)), (rec.clone(), dir.clone()));
    fs::remove_file(current.join("debugfs")).unwrap();
    assert!(rec.mismatch(&fx.plan).unwrap().contains("debugfs is missing"));
    assert!(rec.outdated(&fx.plan));
    p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(rec.mismatch(&fx.plan), None);

    // Another pin: no other snapshots, the new programs under the same paths.
    let hash = fx.plan.assets_hash();
    let tar = e2fsprogs_tar("e2fsprogs-1.1-1", "new");
    fx.plan.e2fsprogs = Some(e2fsprogs_pin("1.1-1", &tar));
    assert_eq!(fx.plan.assets_hash(), hash);
    let why = rec.mismatch(&fx.plan).unwrap();
    assert!(why.contains("1.0-1 differ from this build's 1.1-1"), "{why}");
    assert!(!rec.outdated(&fx.plan), "this build's own, to another lock");
    let earlier = InstalledAssets {
        propel_version: "0.0.1".into(),
        ..rec
    };
    assert!(earlier.outdated(&fx.plan));
    let newer = fx.plan.clone();
    let p = provider(Fake::with([(E2FSPROGS_URL.to_owned(), vec![ok(&tar)])].into()));
    let (_, stats) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!((stats.downloads, stats.cached), (1, 0));
    assert_eq!(fs::read(&paths[0]).unwrap(), b"new mke2fs");
    assert_eq!(
        fs::read(dir.join("mke2fs")).unwrap(),
        b"old mke2fs",
        "beside them"
    );
    // The earlier build again: its own are still there.
    let before = ino();
    let fx = hvf_fixture(Some(status(404)));
    let (back, stats) = provider(Fake::with(fx.routes.clone()))
        .ensure(&fx.plan, &store, &NoProgress)
        .unwrap();
    assert_eq!((stats.downloads, ino()), (0, before));
    assert_eq!((back.e2fsprogs.unwrap().missing, current_of(&store)), (None, dir));
    let (rt, _) = p.ensure(&newer, &store, &NoProgress).unwrap();
    assert_eq!(rt.e2fsprogs.as_ref().unwrap().version, "1.1-1");
    assert_eq!(record(&store).mismatch(&newer), None);
}

/// Those of an earlier pin stand in for ones that can't be had, but never damaged ones.
#[test]
fn damaged_e2fsprogs_are_no_substitute() {
    // As `Source::find` looks, at the link of this test's own home.
    thread_local! {
        static LINK: RefCell<PathBuf> = RefCell::default();
    }
    fn there() -> Option<crate::tool::Source> {
        let link = LINK.with_borrow(Clone::clone);
        link.join("mke2fs").is_file().then(|| crate::tool::Source::Own {
            version: "1.0-1".into(),
            dir: link,
        })
    }
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let current = store.current_e2fsprogs();
    LINK.set(current.clone());
    let fx = hvf_fixture(None);
    provider(Fake::with(fx.routes.clone()))
        .ensure(&fx.plan, &store, &NoProgress)
        .unwrap();
    let old = current_of(&store);
    let mut newer = hvf_fixture(Some(status(404)));
    newer.plan.e2fsprogs.as_mut().unwrap().sha256 = Sha256Hex::of(b"not published yet");
    let ensure = |fx: &Fixture| {
        let p = LocalBuildProvider {
            e2fsprogs: there,
            ..provider(Fake::with(fx.routes.clone()))
        };
        p.ensure(&fx.plan, &store, &NoProgress)
    };
    let (rt, _) = ensure(&newer).unwrap();
    assert!(rt.e2fsprogs.unwrap().missing.is_some());
    assert_eq!(current_of(&store), old, "whole ones go on");
    // Damaged since, of the same size.
    fs::write(old.join("e2fsck"), "bad e2fsck").unwrap();
    let e = ensure(&newer).unwrap_err();
    assert!(e.to_string().contains("no other e2fsprogs"), "{e}");
    assert!(!old.exists() && !current.exists(), "nobody runs them any more");
    // The pinned ones themselves, damaged, with no archive to put them right.
    provider(Fake::with(fx.routes.clone()))
        .ensure(&fx.plan, &store, &NoProgress)
        .unwrap();
    fs::write(old.join("e2fsck"), "bad e2fsck").unwrap();
    fs::remove_dir_all(store.dl_dir()).unwrap();
    assert!(ensure(&hvf_fixture(Some(status(404)))).is_err());
    assert!(!old.exists());
}

#[test]
fn e2fsprogs_that_cant_be_had_are_done_without_only_where_there_are_others() {
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    for (reply, why) in [(status(404), "HTTP 404"), (Reply::Io, "")] {
        let fx = hvf_fixture(Some(reply));
        // None at all: nothing else is even asked for.
        let t = Fake::with(fx.routes.clone());
        let e = provider(t.clone())
            .ensure(&fx.plan, &store, &NoProgress)
            .unwrap_err();
        assert_eq!(e.exit_code(), 10);
        for says in [
            E2FSPROGS_URL,
            why,
            "no other e2fsprogs",
            crate::tool::E2FSPROGS_INSTALL,
        ] {
            assert!(e.to_string().contains(says), "{says}: {e}");
        }
        assert!(t.urls().iter().all(|u| u == E2FSPROGS_URL), "{:?}", t.urls());
        slept();
    }
    let fx = hvf_fixture(Some(status(404)));
    let p = LocalBuildProvider {
        e2fsprogs: || Some(crate::tool::Source::Installed("/opt/e2".into())),
        ..provider(Fake::with(fx.routes.clone()))
    };
    let said = Steps::default();
    let (rt, _) = p.ensure(&fx.plan, &store, &said).unwrap();
    let own = rt.e2fsprogs.clone().unwrap();
    assert!(own.programs.is_empty() && own.missing.as_ref().unwrap().ends_with("HTTP 404"));
    let said = said.0.into_inner().join("\n");
    assert!(
        said.contains("Going on with the installed ones (/opt/e2): download of https://"),
        "{said}"
    );
    // Not tried again with every command; the next `ensure` (`setup`, another build) does.
    let rec = record(&store);
    assert_eq!((rec.mismatch(&fx.plan), rec.outdated(&fx.plan)), (None, false));
    let earlier = InstalledAssets {
        propel_version: "0.0.1".into(),
        ..rec
    };
    assert!(earlier.outdated(&fx.plan));
    let p = provider(Fake::with(hvf_fixture(None).routes));
    let (rt, _) = p.ensure(&fx.plan, &store, &NoProgress).unwrap();
    assert_eq!(rt.e2fsprogs.unwrap().programs.len(), 5);
}

#[test]
fn an_archive_that_isnt_the_pinned_e2fsprogs_is_refused() {
    let others: fn() -> _ = || Some(crate::tool::Source::Installed("/opt/e2".into()));
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let ensure = |fx: &Fixture| {
        let p = LocalBuildProvider {
            e2fsprogs: others,
            ..provider(Fake::with(fx.routes.clone()))
        };
        p.ensure(&fx.plan, &store, &NoProgress).unwrap_err()
    };
    let e = ensure(&hvf_fixture(Some(ok(b"something else"))));
    assert_eq!(e.exit_code(), 10, "{e}");
    assert!(!store.dl_dir().exists() || fs::read_dir(store.dl_dir()).unwrap().next().is_none());
    // The pinned one, without what is to be in it.
    let mut fx = hvf_fixture(None);
    fx.plan.e2fsprogs.as_mut().unwrap().strip = "e2fsprogs-9".into();
    let e = ensure(&fx);
    assert!(e.to_string().contains("has no e2fsprogs-9/mke2fs"), "{e}");
    assert!(!store.current_e2fsprogs().exists() && !store.build_dir().exists());
}
