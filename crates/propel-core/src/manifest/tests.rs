use super::*;
use crate::digest::Sha256Hex;
use serde_json::json;

pub(crate) const ROOTFS: &str =
    "/var/lib/propel/runtime/rootfs/0b5d8d3b7d6ac9d1f3c1b1a2c4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f607.ext4";
pub(crate) const SERVER: &str =
    "/var/lib/propel/images/sha256-9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08.ext4";

fn d(n: u8) -> Digest {
    Digest([n; 32])
}
fn h(n: u8) -> Sha256Hex {
    Sha256Hex([n; 32])
}

/// The spec §2.2 example with concrete values.
/// [`sample`] with its images where `store` keeps them (as a build or a pull records them).
pub(crate) fn sample_in(store: &crate::store::Store) -> Manifest {
    let mut m = sample();
    crate::remote::pull::confine_images(store, &mut m).unwrap();
    m
}

pub(crate) fn sample() -> Manifest {
    let mut m = Manifest {
        schema: SNAPSHOT_SCHEMA.into(),
        id: "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W".into(),
        name: Some("lp-demo".into()),
        state: SnapshotState::Ready,
        created_at: "2026-12-09T14:02:11Z".parse().unwrap(),
        max_age_s: 604_800,
        expires_at: "2026-12-16T14:02:11Z".parse().unwrap(),
        lifecycle: Lifecycle::Ephemeral,
        fingerprint: Fingerprint {
            vmm: Vmm {
                name: "firecracker".into(),
                version: "1.18.0".into(),
                sha256: h(0xfc),
                extra: Map::new(),
            },
            host_kernel: HostKernel {
                release: "7.0.0-1020-azure".into(),
                version: "#20-Ubuntu SMP PREEMPT_DYNAMIC Tue Nov 18 12:00:00 UTC 2026".into(),
                extra: Map::new(),
            },
            cpu_fingerprint: d(0xc9),
            arch: Arch::X86_64.into(),
            recipe_hash: d(0x7e),
            assets_hash: d(0xa5),
            memory_mib: 2048,
            vcpus: 2,
            boot_memory: BootMemory::Anon4k,
            disk_mode: DiskMode::EphemeralOverlay,
            disk_generation: None,
            extra: Map::new(),
        },
        fingerprint_hash: d(0),
        artifacts: Artifacts {
            vmstate: FileDigest {
                sha256: h(1),
                bytes: 27_648,
                extra: Map::new(),
            },
            images: vec![
                ImageRef {
                    role: ImageRole::Rootfs,
                    path: ROOTFS.into(),
                    sha256: h(2),
                    bytes: 1_073_741_824,
                    extra: Map::new(),
                },
                ImageRef {
                    role: ImageRole::Server,
                    path: SERVER.into(),
                    sha256: h(3),
                    bytes: 335_544_320,
                    extra: Map::new(),
                },
            ],
            mem: MemArtifact {
                bytes: 2_147_483_648,
                nonzero_bytes: 1_426_063_360,
                tiers: Tiers {
                    hot: Some(HotTier {
                        kind: HotKind::Hugetlbfs,
                        path: "/run/propel/hugetlbfs/snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W.mem".into(),
                        extra: Map::new(),
                    }),
                    disk: Some(DiskTier {
                        state: DiskTierState::Ready,
                        format: crate::chunks::FORMAT.into(),
                        page_bytes: crate::chunks::DEFAULT_PAGE_BYTES,
                        compression: crate::chunks::COMPRESSION.into(),
                        bytes: 547_356_672,
                        index_sha256: h(4),
                        extra: Map::new(),
                    }),
                    remote: None,
                    extra: Map::new(),
                },
                extra: Map::new(),
            },
            extra: Map::new(),
        },
        guest: GuestInfo {
            up_by_line: None,
            ports: vec![
                GuestPort {
                    guest: 25565,
                    proto: propel_proto::api::PortProto::Tcp,
                    role: Some(propel_proto::api::PortRole::Game),
                    extra: Map::new(),
                },
                GuestPort {
                    guest: 8123,
                    proto: propel_proto::api::PortProto::Tcp,
                    role: None,
                    extra: Map::new(),
                },
            ],
            server: ServerInfo {
                kind: crate::recipe::ServerType::Paper,
                version: "26.3".into(),
                build: 273,
                protocol: 777,
                extra: Map::new(),
            },
            java_args: crate::resolved::jvm_args(
                Default::default(),
                propel_proto::api::BackendId::Firecracker,
                2048,
                2,
                1024,
                &[],
            ),
            egress: crate::recipe::Egress::None,
            debug_exec: true,
            extra: Map::new(),
        },
        stats: [
            ("bake_ms", 24_120),
            ("boot_to_ready_ms", 14_710),
            ("settle_ms", 20_000),
            ("prep_ms", 1_640),
            ("pause_ms", 2),
            ("snapshot_create_ms", 980),
            ("hot_copy_ms", 610),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), Value::from(v)))
        .collect(),
        extra: Map::new(),
    };
    m.seal().unwrap();
    m
}

fn golden_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/manifest-v1.json")
}

#[test]
fn matches_the_committed_golden_file() {
    let bytes = sample().to_json_pretty();
    let path = golden_path();
    if std::env::var_os("PROPEL_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    let golden = std::fs::read(&path).expect("golden file (regenerate with PROPEL_UPDATE_GOLDEN=1)");
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        String::from_utf8(golden).unwrap()
    );
}

#[test]
fn golden_file_parses_and_verifies() {
    let m = Manifest::from_json(&std::fs::read(golden_path()).unwrap()).unwrap();
    assert_eq!(m, sample());
    assert_eq!(m.fingerprint_hash, m.fingerprint.hash().unwrap());
}

#[test]
fn spec_shape_is_exact() {
    let v = serde_json::to_value(sample()).unwrap();
    assert_eq!(
        v["fingerprint"]["disk_generation"],
        Value::Null,
        "always present, null in v0.1"
    );
    assert_eq!(v["fingerprint"]["boot_memory"], json!("anon-4k"));
    assert_eq!(v["fingerprint"]["disk_mode"], json!("ephemeral-overlay"));
    assert_eq!(v["fingerprint"]["arch"], json!("x86_64"));
    assert_eq!(v["lifecycle"], json!("ephemeral"));
    assert_eq!(v["created_at"], json!("2026-12-09T14:02:11Z"));
    assert_eq!(
        v["artifacts"]["mem"]["tiers"]["disk"]["format"],
        json!("propel.chunks/v1")
    );
    assert_eq!(v["guest"]["server"]["type"], json!("paper"));
    assert!(
        v["fingerprint"]["cpu_fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert_eq!(v["artifacts"]["vmstate"]["sha256"].as_str().unwrap().len(), 64);
}

#[test]
fn unknown_fields_and_values_survive_a_round_trip() {
    let mut v = serde_json::to_value(sample()).unwrap();
    v["future_top"] = json!({"x": 1});
    v["lifecycle"] = json!("durable");
    v["state"] = json!("hibernated");
    v["fingerprint"]["disk_mode"] = json!("durable-volume");
    v["fingerprint"]["disk_generation"] = json!({"volume_id": "vol_1", "generation": 17});
    v["fingerprint"]["future_fp"] = json!("y");
    // Re-seal with the v0.2 writer's hash: JCS over the fingerprint *including* future fields.
    let fp_hash = crate::jcs::digest(&v["fingerprint"]).unwrap();
    v["fingerprint_hash"] = json!(fp_hash.to_string());
    let bytes = serde_json::to_vec(&v).unwrap();

    let m = Manifest::from_json(&bytes).unwrap();
    assert_eq!(m.lifecycle, Lifecycle::Durable);
    assert_eq!(m.state, SnapshotState::Other("hibernated".into()));
    assert_eq!(m.fingerprint.disk_mode, DiskMode::DurableVolume);
    assert_eq!(
        m.fingerprint.disk_generation,
        Some(DiskGeneration {
            volume_id: "vol_1".into(),
            generation: 17,
            extra: Map::new(),
        })
    );
    assert_eq!(m.fingerprint.extra["future_fp"], json!("y"));
    assert_eq!(m.extra["future_top"], json!({"x": 1}));
    // Writing it back loses nothing.
    assert_eq!(serde_json::to_value(&m).unwrap(), v);
}

/// Unknown fields nested anywhere in the manifest survive a v0.1 read-modify-write, and
/// unknown enum values deep inside it parse instead of failing the whole manifest.
#[test]
fn nested_unknown_fields_and_values_survive_a_round_trip() {
    let mut v = serde_json::to_value(sample()).unwrap();
    v["fingerprint"]["vmm"]["future"] = json!(1);
    v["fingerprint"]["host_kernel"]["future"] = json!(2);
    v["fingerprint"]["arch"] = json!("riscv64");
    v["artifacts"]["future"] = json!(3);
    v["artifacts"]["vmstate"]["future"] = json!(4);
    v["artifacts"]["images"][0]["role"] = json!("volume");
    v["artifacts"]["images"][1]["future"] = json!(5);
    v["artifacts"]["mem"]["future"] = json!(6);
    v["artifacts"]["mem"]["tiers"]["future"] = json!(7);
    v["artifacts"]["mem"]["tiers"]["hot"]["kind"] = json!("cxl");
    v["artifacts"]["mem"]["tiers"]["disk"]["state"] = json!("uploading");
    v["guest"]["future"] = json!(8);
    v["guest"]["ports"][0]["proto"] = json!("sctp");
    v["guest"]["ports"][1]["future"] = json!(9);
    v["guest"]["server"]["type"] = json!("forge");
    v["guest"]["server"]["future"] = json!(10);
    v["guest"]["egress"] = json!("allowlist");
    v["stats"]["future_ms"] = json!({"p50": 1.5});
    let fp_hash = crate::jcs::digest(&v["fingerprint"]).unwrap();
    v["fingerprint_hash"] = json!(fp_hash.to_string());

    let m = Manifest::from_json(&serde_json::to_vec(&v).unwrap()).unwrap();
    assert_eq!(m.fingerprint.arch, SnapshotArch::Other("riscv64".into()));
    assert_eq!(m.artifacts.images[0].role, ImageRole::Other("volume".into()));
    assert_eq!(
        m.artifacts.mem.tiers.hot.as_ref().unwrap().kind,
        HotKind::Other("cxl".into())
    );
    assert_eq!(
        m.guest.server.kind,
        crate::recipe::ServerType::Other("forge".into())
    );
    assert_eq!(serde_json::to_value(&m).unwrap(), v);
}

fn remote_tier() -> RemoteTier {
    RemoteTier {
        state: RemoteTierState::Ready,
        store: "https://s3.example.com/bkt".into(),
        key_prefix: "propel/snapshots/fp/snp_1".into(),
        format: "propel.chunks/v1".into(),
        page_bytes: 4096,
        compression: "zstd-1".into(),
        index_sha256: h(3),
        chunks_sha256: h(4),
        bytes: 1 << 20,
        public: false,
        trusted: false,
        extra: Extra::default(),
    }
}

/// A remote tier round-trips; it is absent from a manifest that has none (v0.1 readers see
/// the same bytes), `public` only when set, and a future state or field survives.
#[test]
fn a_remote_tier_round_trips_and_stays_forward_compatible() {
    let plain = serde_json::to_value(sample()).unwrap();
    assert!(plain["artifacts"]["mem"]["tiers"].get("remote").is_none());

    let mut m = sample();
    m.artifacts.mem.tiers.remote = Some(remote_tier());
    let v = serde_json::to_value(&m).unwrap();
    let r = &v["artifacts"]["mem"]["tiers"]["remote"];
    assert_eq!(r["state"], "ready");
    assert!(r.get("public").is_none());
    // Outside the fingerprint: a pushed snapshot still verifies.
    assert_eq!(Manifest::from_json(&serde_json::to_vec(&m).unwrap()).unwrap(), m);

    let mut w = v.clone();
    w["artifacts"]["mem"]["tiers"]["remote"]["state"] = json!("replicating");
    w["artifacts"]["mem"]["tiers"]["remote"]["public"] = json!(true);
    w["artifacts"]["mem"]["tiers"]["remote"]["future"] = json!(1);
    let back: Manifest = serde_json::from_value(w.clone()).unwrap();
    let t = back.artifacts.mem.tiers.remote.as_ref().unwrap();
    assert_eq!(t.state, RemoteTierState::Other("replicating".into()));
    assert!(t.public);
    assert_eq!(serde_json::to_value(&back).unwrap(), w);
}

#[test]
fn rejects_foreign_schemas_and_tampering() {
    let good = serde_json::to_value(sample()).unwrap();

    let mut v2 = good.clone();
    v2["schema"] = json!("propel.snapshot/v2");
    let e = Manifest::from_json(&serde_json::to_vec(&v2).unwrap()).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::UnsupportedSnapshot);
    assert!(e.to_string().contains("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W"), "{e}");

    let mut none = good.clone();
    none.as_object_mut().unwrap().remove("schema");
    none.as_object_mut().unwrap().remove("id");
    let e = Manifest::from_json(&serde_json::to_vec(&none).unwrap()).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::UnsupportedSnapshot);

    let mut tampered = good.clone();
    tampered["fingerprint"]["host_kernel"]["release"] = json!("7.0.0-1018-aws");
    let e = Manifest::from_json(&serde_json::to_vec(&tampered).unwrap()).unwrap_err();
    assert!(e.to_string().contains("does not match fingerprint"), "{e}");

    let mut malformed = good.clone();
    malformed["max_age_s"] = json!("soon");
    let e = Manifest::from_json(&serde_json::to_vec(&malformed).unwrap()).unwrap_err();
    assert!(e.to_string().contains("manifest is malformed"), "{e}");

    let e = Manifest::from_json(b"{").unwrap_err();
    assert!(e.to_string().contains("manifest is not JSON"), "{e}");
}

#[test]
fn fingerprint_hash_covers_every_field() {
    let base = sample().fingerprint;
    let h0 = base.hash().unwrap();
    let mut variants: Vec<Fingerprint> = Vec::new();
    let mut f = base.clone();
    f.vmm.version = "1.19.0".into();
    variants.push(f);
    let mut f = base.clone();
    f.memory_mib = 4096;
    variants.push(f);
    let mut f = base.clone();
    f.vcpus = 4;
    variants.push(f);
    let mut f = base.clone();
    f.recipe_hash = d(1);
    variants.push(f);
    let mut f = base.clone();
    f.disk_generation = Some(DiskGeneration {
        volume_id: "v".into(),
        generation: 1,
        extra: Map::new(),
    });
    variants.push(f);
    let mut f = base.clone();
    f.arch = Arch::Aarch64.into();
    variants.push(f);
    for v in variants {
        assert_ne!(v.hash().unwrap(), h0);
    }
}

#[test]
fn api_view_flattens_manifest_with_eligibility() {
    let m = sample();
    let view = m.to_api(&crate::eligibility::Eligibility::default());
    let v = serde_json::to_value(&view).unwrap();
    assert_eq!(v["id"], json!(m.id));
    assert_eq!(v["eligible"], json!(true));
    assert_eq!(v["ineligible_reasons"], json!([]));
    assert!(v.get("cached").is_none());
    let back: propel_proto::api::Snapshot<Manifest> = serde_json::from_value(v).unwrap();
    assert_eq!(back.manifest, m);
    assert!(Arch::host().is_some());
}
