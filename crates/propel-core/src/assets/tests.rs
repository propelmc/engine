use super::*;

pub(crate) fn payload() -> GuestPayload {
    GuestPayload {
        guest_init: b"init".to_vec(),
        agent_jar: b"jar".to_vec(),
        flush_jar: b"flush".to_vec(),
        renew_jar: b"renew".to_vec(),
        load_jar: b"load".to_vec(),
    }
}

/// These assets as installed in `store`.
pub(crate) fn installed(store: &AssetStore) -> installed::InstalledAssets {
    std::fs::create_dir_all(&store.runtime).unwrap();
    let f = |n: &str| {
        let p = store.runtime.join(n);
        std::fs::write(&p, n).unwrap();
        installed::InstalledFile::record(&p).unwrap()
    };
    let plan = plan(Arch::X86_64);
    let rt = RuntimeAssets {
        assets_hash: plan.assets_hash(),
        firecracker: Some(f("fc")),
        kernel: Some(f("k")),
        runsc: None,
        e2fsprogs: None,
        rootfs: f("r"),
    };
    installed::InstalledAssets::new(&plan, AssetLock::embedded().provider, &rt)
}

fn plan(arch: Arch) -> AssetPlan {
    AssetPlan::new(&AssetLock::embedded(), arch, payload())
}

#[test]
fn the_embedded_lock_pins_the_spec_assets() {
    let l = AssetLock::embedded();
    assert_eq!(
        (l.schema, l.provider, l.rootfs_build),
        (1, ProviderKind::LocalBuild, 2)
    );
    assert_eq!(l.firecracker.version, "1.18.0");
    assert_eq!(l.kernel.version, "6.1.155");
    assert_eq!(l.jdk.version, "25.0.5.1+2");
    assert_eq!(l.fonts.version, "2.37");
    assert!(l.fonts.url.ends_with("/dejavu-fonts-ttf-2.37.zip"));
    assert_eq!(l.base.image, "debian:trixie-slim");
    // Spec §2.4 pins, verified against the live objects when the lock was written.
    assert_eq!(
        l.kernel.x86_64.sha256.to_string(),
        "e20e46d0c36c55c0d1014eb20576171b3f3d922260d9f792017aeff53af3d4f2"
    );
    assert_eq!(
        l.kernel.aarch64.sha256.to_string(),
        "e3544b10603acbf3db492cb52e000d22ba202cb4b63b9add027565683e11c591"
    );
    assert_eq!(
        l.base.index_digest.to_string(),
        "sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0"
    );
    assert!(l.jdk.x86_64.sha256.to_string().starts_with("760f91b2"));
    assert!(l.jdk.aarch64.sha256.to_string().starts_with("c37879e0"));
    for arch in [Arch::X86_64, Arch::Aarch64] {
        let a = arch.as_str();
        assert!(
            l.firecracker
                .get(arch)
                .url
                .ends_with(&format!("firecracker-v1.18.0-{a}.tgz"))
        );
        assert!(
            l.firecracker
                .get(arch)
                .member
                .ends_with(&format!("firecracker-v1.18.0-{a}"))
        );
        assert!(l.kernel.get(arch).url.contains(&format!("/{a}/vmlinux-6.1.155")));
        assert_eq!(l.base.for_arch(arch).layers.len(), 1);
    }
    assert_eq!(l.base.sources.len(), 2);
}

#[test]
fn the_jdk_matches_the_agent_build_pin() {
    // One Temurin for the guard-agent build (`guest/agent/jdk.toml`) and the guest runtime.
    let pin: toml::Value = toml::from_str(include_str!("../../../../guest/agent/jdk.toml")).unwrap();
    let l = AssetLock::embedded();
    assert_eq!(pin["version"].as_str(), Some(l.jdk.version.as_str()));
    for (arch, key) in [(Arch::X86_64, "linux-x86_64"), (Arch::Aarch64, "linux-aarch64")] {
        let p = &pin["platform"][key];
        assert_eq!(p["url"].as_str(), Some(l.jdk.get(arch).url.as_str()));
        assert_eq!(
            p["sha256"].as_str().map(str::to_owned),
            Some(l.jdk.get(arch).sha256.to_string())
        );
    }
}

#[test]
fn a_lock_without_fonts_gets_the_embedded_ones() {
    let (before, rest) = EMBEDDED_LOCK.split_once("\n[fonts]\n").unwrap();
    let after = &rest[rest.find("\n[").unwrap()..];
    let lock = AssetLock::parse(&format!("{before}{after}"), "old.toml").unwrap();
    assert_eq!(lock, AssetLock::embedded());
}

/// What is built, what is downloaded and what the notice says are the same release.
#[test]
fn the_e2fsprogs_are_the_ones_third_party_builds() {
    let pin = include_str!("../../../../third_party/e2fsprogs/pin.env");
    let of = |key: &str| pin.lines().find_map(|l| l.strip_prefix(key)).unwrap();
    let version = format!("{}-{}", of("VERSION="), of("REVISION="));
    let l = AssetLock::embedded().e2fsprogs;
    let release = format!("e2fsprogs-{version}");
    assert_eq!((&l.version, &l.strip), (&version, &release));
    assert_eq!(
        l.url,
        format!(
            "https://github.com/propelmc/engine/releases/download/{release}/{release}-aarch64-apple-darwin.tar.gz"
        )
    );
    let notice = include_str!("../../../../third_party/e2fsprogs/NOTICE");
    // `build.sh` packs the programs that Propel looks for.
    let build = include_str!("../../../../third_party/e2fsprogs/build.sh");
    let programs = build.lines().find_map(|l| l.strip_prefix("programs=(")).unwrap();
    assert_eq!(programs, format!("{})", crate::tool::E2FSPROGS.join(" ")));
    for name in crate::tool::E2FSPROGS.into_iter().chain([release.as_str()]) {
        assert!(notice.contains(name), "{name}");
    }
}

#[test]
fn only_macos_own_vms_take_e2fsprogs_and_no_hash_covers_them() {
    let lock = AssetLock::embedded();
    let plan = |lock: &AssetLock, b| AssetPlan::for_backend(lock, Arch::Aarch64, payload(), b).unwrap();
    for b in [BackendId::Firecracker, BackendId::Gvisor] {
        assert_eq!(plan(&lock, b).e2fsprogs, None);
    }
    let own = plan(&lock, BackendId::Hvf);
    assert_eq!(own.e2fsprogs.as_ref(), Some(&lock.e2fsprogs));
    assert!(!own.hash_inputs().to_string().contains("e2fsprogs"));
    let mut newer = lock.clone();
    newer.e2fsprogs.sha256 = Sha256Hex::of(b"newer");
    assert_eq!(plan(&newer, BackendId::Hvf).assets_hash(), own.assets_hash());
    // A lock from before there were any.
    let (before, rest) = EMBEDDED_LOCK.split_once("\n[e2fsprogs]\n").unwrap();
    let after = &rest[rest.find("\n[").unwrap()..];
    let old = AssetLock::parse(&format!("{before}{after}"), "old.toml").unwrap();
    assert_eq!(old, lock);
}

#[test]
fn lock_validation_errors_name_the_problem() {
    let base = EMBEDDED_LOCK;
    let cases = [
        (
            base.replace("schema = 1", "schema = 2"),
            "schema must be 1, not 2",
        ),
        (
            base.replace("provider = \"local-build\"", "provider = \"s3\""),
            "unknown variant `s3`, expected `local-build` or `github-release`",
        ),
        (
            base.replace("https://s3.amazonaws.com", "http://s3.amazonaws.com"),
            "is not an https:// URL",
        ),
        (
            base.replace(
                "https://github.com/dejavu-fonts",
                "http://github.com/dejavu-fonts",
            ),
            "is not an https:// URL",
        ),
        (
            base.replace("version = \"1.47.4-1\"", "version = \"../../../x\""),
            "\"../../../x\" is not a version",
        ),
        (
            base.replace("version = \"1.47.4-1\"", "version = \"current\""),
            "\"current\" is not a version",
        ),
        (
            base.replace("version = \"6.1.155\"", "version = \"6/1\""),
            "\"6/1\" is not a version",
        ),
        (
            base.replace("https://github.com/propelmc", "http://github.com/propelmc"),
            "is not an https:// URL",
        ),
        (
            base.replace(
                "registry = \"https://public.ecr.aws\"",
                "registry = \"https://public.ecr.aws/\"",
            ),
            "no trailing slash",
        ),
        (
            base.replace(
                "vnd.oci.image.layer.v1.tar+gzip",
                "vnd.oci.image.layer.v1.tar+zstd",
            ),
            "only gzip tar layers",
        ),
        (format!("{base}\nsurprise = true\n"), "unknown field"),
        (
            base.replace(
                "e20e46d0c36c55c0d1014eb20576171b3f3d922260d9f792017aeff53af3d4f2",
                "E20E",
            ),
            "expected a sha256 as 64 lowercase hex chars",
        ),
    ];
    for (text, want) in cases {
        let e = AssetLock::parse(&text, "test.toml").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains(want), "want {want:?} in {e}");
        assert!(e.to_string().contains("test.toml: "), "{e}");
    }
    // Empty sources and empty layers.
    let mut l: toml::Value = toml::from_str(base).unwrap();
    l["base"]["sources"] = toml::Value::Array(vec![]);
    let e = AssetLock::parse(&toml::to_string(&l).unwrap(), "x").unwrap_err();
    assert!(e.to_string().contains("at least one registry"), "{e}");
    let mut l: toml::Value = toml::from_str(base).unwrap();
    l["base"]["aarch64"]["layers"] = toml::Value::Array(vec![]);
    let e = AssetLock::parse(&toml::to_string(&l).unwrap(), "x").unwrap_err();
    assert!(e.to_string().contains("base.aarch64 has no layers"), "{e}");

    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("assets.lock.toml");
    let e = AssetLock::from_file(&p).unwrap_err();
    assert_eq!(e.exit_code(), 5);
    std::fs::write(&p, base).unwrap();
    assert_eq!(AssetLock::from_file(&p).unwrap(), AssetLock::embedded());
}

#[test]
fn assets_hash_is_deterministic_and_ignores_urls_and_provider() {
    let a = plan(Arch::X86_64).assets_hash();
    assert_eq!(a, plan(Arch::X86_64).assets_hash());
    // Reformatted, re-ordered, mirrored and switched to Option 1: same inputs, same hash.
    let mut l: toml::Value = toml::from_str(EMBEDDED_LOCK).unwrap();
    l["provider"] = "github-release".into();
    l["kernel"]["x86_64"]["url"] = "https://mirror.example.com/vmlinux".into();
    l["base"]["sources"].as_array_mut().unwrap().reverse();
    let pretty = toml::to_string_pretty(&l).unwrap();
    let other = AssetPlan::new(&AssetLock::parse(&pretty, "x").unwrap(), Arch::X86_64, payload());
    assert_eq!(other.assets_hash(), a);
    assert_ne!(plan(Arch::Aarch64).assets_hash(), a);
}

#[test]
fn assets_hash_covers_every_input() {
    let base = plan(Arch::X86_64);
    let h = base.assets_hash();
    let mut variants: Vec<AssetPlan> = Vec::new();
    let mut p = base.clone();
    p.payload.guest_init.push(0);
    variants.push(p);
    let mut p = base.clone();
    p.payload.agent_jar.push(0);
    variants.push(p);
    let mut p = base.clone();
    p.payload.flush_jar.push(0);
    variants.push(p);
    let mut p = base.clone();
    p.payload.renew_jar.push(0);
    variants.push(p);
    let mut p = base.clone();
    p.payload.load_jar.push(0);
    variants.push(p);
    let mut p = base.clone();
    p.rootfs_build += 1;
    variants.push(p);
    let mut p = base.clone();
    p.kernel.sha256 = crate::digest::Sha256Hex::of(b"k");
    variants.push(p);
    let mut p = base.clone();
    p.firecracker.binary_sha256 = crate::digest::Sha256Hex::of(b"f");
    variants.push(p);
    let mut p = base.clone();
    p.jdk.strip = "jdk".into();
    variants.push(p);
    let mut p = base.clone();
    p.base.layers[0].digest = Digest::of(b"l");
    variants.push(p);
    let mut p = base.clone();
    p.base.manifest_digest = Digest::of(b"m");
    variants.push(p);
    let mut p = base.clone();
    p.jdk_version = "26".into();
    variants.push(p);
    let mut p = base.clone();
    p.fonts.sha256 = crate::digest::Sha256Hex::of(b"d");
    variants.push(p);
    for (i, v) in variants.iter().enumerate() {
        assert_ne!(v.assets_hash(), h, "variant {i}");
    }
    let inputs = base.hash_inputs();
    assert_eq!(inputs["schema"], "propel.assets/v1");
    assert_eq!(
        inputs["rootfs"]["files"].as_object().unwrap().len(),
        rootfs::ROOTFS_FILES.len()
    );
    let text = inputs.to_string();
    assert!(!text.contains("https://"), "no URLs in the hashed inputs: {text}");
    assert!(!text.contains("local-build"), "no provider in the hashed inputs");
}

/// Pins the hash of a fixed payload: changing the lock, the rootfs files or the hash recipe must
/// be a deliberate, visible change here (every installed rootfs is named by this hash).
#[test]
fn assets_hash_golden() {
    let expected_inputs = serde_json::json!({
        "schema": "propel.assets/v1",
        "arch": "x86_64",
        "rootfs_build": 2,
        "firecracker": {
            "version": "1.18.0",
            "sha256": "1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd",
            "binary_sha256": "b33f46cd6d88834cf6a4f8d184f08f219809c636236bffd286d233a60602a2ba"
        },
        "kernel": { "version": "6.1.155", "sha256": "e20e46d0c36c55c0d1014eb20576171b3f3d922260d9f792017aeff53af3d4f2" },
        "jdk": { "version": "25.0.5.1+2", "sha256": "760f91b22c3efc9bd1b64ff950598231be82928cc807e30691a0e7a2995a62c0", "strip": "jdk-25.0.5.1+2" },
        "fonts": { "version": "2.37", "sha256": "7576310b219e04159d35ff61dd4a4ec4cdba4f35c00e002a136f00e96a908b0a", "strip": "dejavu-fonts-ttf-2.37" },
        "base": {
            "image": "debian:trixie-slim",
            "index_digest": "sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0",
            "manifest_digest": "sha256:ab3b3c8c5159eebfca4376430132d53c4d425f869c765ecbe47177a030da575d",
            "layers": ["sha256:40748add9f4f6f944f334cbfc286590d6e93f60fb06f6ee7ffa1b894080ad861"]
        },
        "guest": {
            "guest_init": crate::digest::Sha256Hex::of(b"init"),
            "guard_agent": crate::digest::Sha256Hex::of(b"jar"),
            "flush_plugin": crate::digest::Sha256Hex::of(b"flush"),
            "renew_agent": crate::digest::Sha256Hex::of(b"renew"),
            "load_agent": crate::digest::Sha256Hex::of(b"load"),
        },
        "rootfs": {
            "guest_init": { "path": "sbin/propel-guest-init", "mode": 0o755 },
            "guard_agent": { "path": "opt/propel/propel-guard-agent.jar", "mode": 0o644 },
            "flush_plugin": { "path": "opt/propel/propel-flush.jar", "mode": 0o644 },
            "renew_agent": { "path": "opt/propel/propel-renew-agent.jar", "mode": 0o644 },
            "load_agent": { "path": "opt/propel/propel-load-agent.jar", "mode": 0o644 },
            "files": {
                "etc/hostname": { "sha256": crate::digest::Sha256Hex::of(b"propel-guest\n"), "mode": 0o644 },
                "opt/propel/java.security.override": {
                    "sha256": crate::digest::Sha256Hex::of(
                        b"networkaddress.cache.ttl=0\nnetworkaddress.cache.negative.ttl=0\n"
                    ),
                    "mode": 0o644
                },
                "opt/jdk/conf/fonts/fontconfig.properties": {
                    "sha256": crate::digest::Sha256Hex::of(
                        include_bytes!("../../../../guest/rootfs/opt/jdk/conf/fonts/fontconfig.properties")
                    ),
                    "mode": 0o644
                },
            },
            "fonts": {
                "files": [
                    ["ttf/DejaVuSans.ttf", "usr/share/fonts/truetype/dejavu"],
                    ["ttf/DejaVuSans-Bold.ttf", "usr/share/fonts/truetype/dejavu"],
                    ["ttf/DejaVuSansMono.ttf", "usr/share/fonts/truetype/dejavu"],
                    ["ttf/DejaVuSansMono-Bold.ttf", "usr/share/fonts/truetype/dejavu"],
                    ["ttf/DejaVuSerif.ttf", "usr/share/fonts/truetype/dejavu"],
                    ["ttf/DejaVuSerif-Bold.ttf", "usr/share/fonts/truetype/dejavu"],
                    ["LICENSE", "usr/share/doc/fonts-dejavu"]
                ],
                "mode": 0o644
            },
            "jdk_dir": "opt/jdk",
            "resolv_conf": "/run/resolv.conf",
            "hosts": "/run/hosts",
            "mount_points": [
                ["proc", 0o555], ["sys", 0o555], ["dev", 0o755], ["run", 0o755], ["tmp", 0o1777],
                ["srv/paper", 0o755], ["srv/server", 0o755]
            ],
            "debris": [".dockerenv", ".dockerinit"],
            "mke2fs": {
                "flags": ["-q", "-F", "-t", "ext4", "-L", "propel-root", "-m", "0"],
                "extended": "root_owner=0:0",
                "headroom_mib": 200
            }
        }
    });
    let p = plan(Arch::X86_64);
    assert_eq!(p.hash_inputs(), expected_inputs);
    assert_eq!(p.assets_hash(), crate::jcs::digest(&expected_inputs).unwrap());
}

#[test]
fn store_layout() {
    let s = AssetStore::new(Path::new("/var/lib/propel"));
    let h = Digest::of(b"x");
    assert_eq!(s.runtime, Path::new("/var/lib/propel/runtime"));
    assert_eq!(
        s.dl(&h.into()),
        Path::new("/var/lib/propel/runtime/dl").join(h.hex())
    );
    assert_eq!(
        s.firecracker("1.18.0", Arch::X86_64),
        Path::new("/var/lib/propel/runtime/firecracker/v1.18.0-x86_64/firecracker")
    );
    assert_eq!(
        s.kernel("6.1.155", Arch::Aarch64),
        Path::new("/var/lib/propel/runtime/kernel/vmlinux-6.1.155-aarch64")
    );
    assert_eq!(
        s.rootfs(&h),
        Path::new("/var/lib/propel/runtime/rootfs").join(format!("sha256-{}.ext4", h.hex()))
    );
    assert_eq!(
        s.installed_lock(),
        Path::new("/var/lib/propel/runtime/assets.lock.json")
    );
    assert_eq!(s.build_dir(), Path::new("/var/lib/propel/runtime/.build"));
}

#[test]
fn providers_and_payload() {
    let t: std::sync::Arc<dyn download::Transport> = std::sync::Arc::new(download::UreqTransport::default());
    for k in [ProviderKind::LocalBuild, ProviderKind::GithubRelease] {
        assert_eq!(provider_for(k, t.clone()).kind(), k);
        assert_eq!(serde_json::to_value(k).unwrap(), k.as_str());
        assert_eq!(k.to_string(), k.as_str());
    }
    match GuestPayload::embedded() {
        Ok(p) => assert!(!p.guest_init.is_empty()),
        Err(e) => assert!(e.to_string().contains("dev build without guest init")),
    }
    assert_eq!(
        plan(Arch::X86_64).summary(),
        "Firecracker 1.18.0, kernel 6.1.155, Temurin 25.0.5.1+2, DejaVu 2.37, debian:trixie-slim"
    );
    NoProgress.step("ignored");
}

#[test]
fn installed_record_round_trips_and_detects_drift() {
    use installed::{InstalledAssets, InstalledFile};
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    std::fs::create_dir_all(&store.runtime).unwrap();
    let file = |name: &str| {
        let p = store.runtime.join(name);
        std::fs::write(&p, name).unwrap();
        InstalledFile::record(&p).unwrap()
    };
    let p = plan(Arch::X86_64);
    let rt = RuntimeAssets {
        assets_hash: p.assets_hash(),
        firecracker: Some(file("fc")),
        kernel: Some(file("k")),
        runsc: None,
        e2fsprogs: None,
        rootfs: file("r"),
    };
    let rec = InstalledAssets::new(&p, ProviderKind::LocalBuild, &rt);
    rec.write(&store).unwrap();
    let back = InstalledAssets::read(&store).unwrap();
    assert_eq!(back, rec);
    assert_eq!(back.runtime(), rt);
    assert_eq!(back.mismatch(&p), None);
    let mut other = p.clone();
    other.payload.guest_init = b"new init".to_vec();
    assert!(
        back.mismatch(&other)
            .unwrap()
            .contains("differ from this build's")
    );
    std::fs::write(store.runtime.join("k"), "changed size").unwrap();
    assert!(back.mismatch(&p).unwrap().starts_with("kernel "));
    let mut foreign = serde_json::to_value(&rec).unwrap();
    foreign["schema"] = "propel.assets-installed/v9".into();
    std::fs::write(store.installed_lock(), foreign.to_string()).unwrap();
    assert!(InstalledAssets::read(&store).is_none());
}

#[test]
fn the_embedded_lock_pins_a_dated_gvisor_release_per_arch() {
    let l = AssetLock::embedded();
    let g = l.gvisor.as_ref().unwrap();
    assert_eq!(g.version, "release-20261207.3");
    for (arch, a, tar, bin) in [
        (
            Arch::X86_64,
            "x86_64",
            "726ecf696617ed84779827efee8ba56c232c96b3954ed8e8dbbfca572c309b14",
            "d73e907af05c58a8098c9fb178e5f6ddf04391842e577510030ee2f5c33a1abc",
        ),
        (
            Arch::Aarch64,
            "aarch64",
            "b5eb766639dff6594dc1f86d995891f677c6dff0cf7bb09a4879dd6c03260d63",
            "86e03ece2b8cb066475e15402f05d0d7cdfb2d439760771d9ccaaf3d547a669e",
        ),
    ] {
        let x = g.get(arch);
        assert_eq!(
            x.url,
            format!("https://storage.googleapis.com/gvisor/releases/release/20261207.3/{a}/gvisor.tar.zstd")
        );
        assert_eq!(x.sha256.to_string(), tar);
        assert_eq!(x.binary_sha256.to_string(), bin);
    }
    // Its URLs are checked like every other.
    let text = EMBEDDED_LOCK.replace(
        "https://storage.googleapis.com/gvisor",
        "http://storage.googleapis.com/gvisor",
    );
    let e = AssetLock::parse(&text, "t.toml").unwrap_err();
    assert!(e.to_string().contains("is not an https:// URL"), "{e}");
}

#[test]
fn a_gvisor_plan_hashes_runsc_instead_of_firecracker_and_the_kernel() {
    let lock = AssetLock::embedded();
    let fc = AssetPlan::for_backend(&lock, Arch::X86_64, payload(), BackendId::Firecracker).unwrap();
    assert_eq!(fc, plan(Arch::X86_64), "the Firecracker plan is unchanged");
    assert_eq!((fc.backend, fc.gvisor.as_ref()), (BackendId::Firecracker, None));
    let gv = AssetPlan::for_backend(&lock, Arch::X86_64, payload(), BackendId::Gvisor).unwrap();
    assert_eq!(gv.backend, BackendId::Gvisor);
    let i = gv.hash_inputs();
    assert_eq!(i["schema"], "propel.assets.gvisor/v1");
    assert_eq!(
        i["gvisor"],
        serde_json::json!({
            "version": "release-20261207.3",
            "sha256": "726ecf696617ed84779827efee8ba56c232c96b3954ed8e8dbbfca572c309b14",
            "binary_sha256": "d73e907af05c58a8098c9fb178e5f6ddf04391842e577510030ee2f5c33a1abc"
        })
    );
    assert!(i.get("firecracker").is_none() && i.get("kernel").is_none(), "{i}");
    // The rootfs it builds is the Firecracker one's: same JDK, base, guest payload and layout.
    let f = fc.hash_inputs();
    for k in ["arch", "rootfs_build", "jdk", "base", "guest", "rootfs"] {
        assert_eq!(i[k], f[k], "{k}");
    }
    assert_ne!(gv.assets_hash(), fc.assets_hash());
    assert_ne!(
        gv.assets_hash(),
        AssetPlan::for_backend(&lock, Arch::Aarch64, payload(), BackendId::Gvisor)
            .unwrap()
            .assets_hash()
    );
    // runsc's pin is in the hash.
    let mut other = gv.clone();
    other.gvisor.as_mut().unwrap().1.binary_sha256 = Sha256Hex::of(b"another runsc");
    assert_ne!(other.assets_hash(), gv.assets_hash());
    assert_eq!(
        gv.summary(),
        "gVisor release-20261207.3, Temurin 25.0.5.1+2, DejaVu 2.37, debian:trixie-slim"
    );
    // A lock without [gvisor] can't plan it.
    let bare = AssetLock { gvisor: None, ..lock };
    let e = AssetPlan::for_backend(&bare, Arch::X86_64, payload(), BackendId::Gvisor).unwrap_err();
    assert_eq!(e.exit_code(), 8);
    assert!(e.to_string().contains("pins no gVisor release"), "{e}");
}

#[test]
fn gvisor_store_layout() {
    let s = AssetStore::new(Path::new("/var/lib/propel"));
    let h = Digest::of(b"x");
    assert_eq!(
        s.runsc("release-20261207.3", Arch::Aarch64),
        Path::new("/var/lib/propel/runtime/gvisor/release-20261207.3-aarch64/runsc")
    );
    assert_eq!(
        s.gvisor_rootfs_dir(&h),
        Path::new("/var/lib/propel/runtime/gvisor/rootfs").join(format!("sha256-{}", h.hex()))
    );
    assert_eq!(
        s.gvisor_roots(),
        Path::new("/var/lib/propel/runtime/gvisor/roots")
    );
    assert_eq!(
        s.installed_lock_for(BackendId::Gvisor),
        Path::new("/var/lib/propel/runtime/gvisor.lock.json")
    );
    assert_eq!(s.installed_lock_for(BackendId::Firecracker), s.installed_lock());
}

#[test]
fn a_recipe_may_not_name_any_of_propels_agents() {
    use propel_proto::guest::{AGENT_JAR, LOAD_JAR, RENEW_JAR};
    for jar in [AGENT_JAR, RENEW_JAR, LOAD_JAR] {
        assert!(rootfs::AGENT_FILE_STEMS.iter().any(|s| jar.contains(s)), "{jar}");
    }
}
