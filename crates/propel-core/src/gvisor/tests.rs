use super::*;
use crate::assets::AssetStore;
use crate::assets::installed::{INSTALLED_SCHEMA, InstalledAssets, InstalledFile};
use crate::digest::Sha256Hex;
use crate::manifest::Arch;
use crate::net::slots::{GuestLink, SlotNet};
use propel_proto::api::BackendId;

fn slot(n: u16) -> Slot {
    SlotNet {
        link: GuestLink::Veth,
        ..SlotNet::default()
    }
    .slot(n)
    .unwrap()
}

fn hash() -> Digest {
    "sha256:4c2e86054d596a952869749f48b299fdab958bd581370b61c1c964460617d64d"
        .parse()
        .unwrap()
}

fn spec() -> SandboxSpec {
    SandboxSpec {
        id: "ins_1".into(),
        dir: "/run/propel/instances/ins_1".into(),
        root: "/var/lib/propel/runtime/gvisor/roots/r-1".into(),
        server_bind: None,
        mode: GuestMode::Run,
        vcpus: 2,
        mem_mib: 2048,
        run_mib: 256,
        tmp_mib: 64,
        slot: 3,
        cgroup: None,
    }
}

fn file(p: &str) -> InstalledFile {
    InstalledFile {
        path: p.into(),
        sha256: Sha256Hex::of(p.as_bytes()),
        bytes: 1,
    }
}

fn installed(runsc: Option<InstalledFile>) -> InstalledAssets {
    InstalledAssets {
        schema: INSTALLED_SCHEMA.into(),
        provider: crate::assets::ProviderKind::LocalBuild,
        arch: Arch::X86_64,
        assets_hash: hash(),
        propel_version: crate::VERSION.into(),
        inputs: serde_json::Value::Null,
        backend: BackendId::Gvisor,
        firecracker: None,
        kernel: None,
        runsc,
        e2fsprogs: None,
        rootfs: file("/h/runtime/rootfs/r.ext4"),
    }
}

#[test]
fn a_runtime_comes_from_a_gvisor_install_only() {
    let store = AssetStore::new(Path::new("/h"));
    let rt = Runtime::from_installed(&installed(Some(file("/h/runtime/gvisor/v/runsc"))), &store).unwrap();
    assert_eq!(rt.runsc, PathBuf::from("/h/runtime/gvisor/v/runsc"));
    assert_eq!(rt.rootfs_image, PathBuf::from("/h/runtime/rootfs/r.ext4"));
    assert_eq!(rt.rootfs_dir, store.gvisor_rootfs_dir(&hash()));
    assert_eq!(rt.roots, store.gvisor_roots());
    assert_eq!(rt.assets_hash, hash());
    // One root per server image, under the roots dir.
    let a = rt.root_dir(Path::new("/var/lib/propel/images/sha256-a.ext4"), "1:2:3:4.5");
    let b = rt.root_dir(Path::new("/var/lib/propel/images/sha256-b.ext4"), "1:2:3:4.5");
    assert_ne!(a, b);
    assert_eq!(a.parent(), Some(rt.roots.as_path()));
    // A Firecracker install has no runsc.
    assert_eq!(Runtime::from_installed(&installed(None), &store), None);
}

#[test]
fn a_root_key_names_the_rootfs_and_the_image() {
    let img = Path::new("/var/lib/propel/images/sha256-a.ext4");
    let k = root_key(&hash(), img, "1:2:3:4.5");
    assert!(k.starts_with("r-") && k.len() == 34, "{k}");
    assert!(k[2..].bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(k, root_key(&hash(), img, "1:2:3:4.5"), "deterministic");
    let other: Digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
        .parse()
        .unwrap();
    assert_ne!(
        k,
        root_key(&other, img, "1:2:3:4.5"),
        "another rootfs, another root"
    );
    assert_ne!(
        k,
        root_key(&hash(), img, "1:2:9:4.5"),
        "another file, another root"
    );
}

#[test]
fn the_slot_names_the_sandbox_netns_and_control_address() {
    let s = slot(5);
    assert_eq!(inner_netns(&s), "propel-g5");
    assert_eq!(control_addr(&s).to_string(), "10.201.5.2:52");
}

#[test]
fn plumbing_builds_the_guest_link_in_both_namespaces() {
    let s = slot(2);
    let plan: Vec<String> = plumb_plan(&s).iter().map(|c| c.join(" ")).collect();
    assert_eq!(
        plan,
        [
            "ip netns add propel-g2",
            "ip -n propel-g2 link add eth0 type veth peer name gv0 netns propel-s2",
            "ip -n propel-g2 link set eth0 address 06:00:AC:10:00:02",
            "ip -n propel-g2 addr add 172.16.0.2/30 dev eth0",
            "ip -n propel-g2 link set eth0 up",
            "ip -n propel-g2 link set lo up",
            "ip -n propel-g2 route add default via 172.16.0.1",
            "ip -n propel-s2 addr add 172.16.0.1/30 dev gv0",
            "ip -n propel-s2 link set gv0 up",
        ]
    );
    // The veth goes before its netns: a new gv0 would collide with one being destroyed.
    let un: Vec<String> = unplumb_plan(&s).iter().map(|c| c.join(" ")).collect();
    assert_eq!(un, ["ip -n propel-s2 link del gv0", "ip netns del propel-g2"]);
}

#[test]
fn the_control_port_is_roots_alone() {
    assert_eq!(
        control_guard_rule("-I", "10.201.0.0/16").join(" "),
        "iptables -w -I OUTPUT -p tcp -d 10.201.0.0/16 --dport 52 -m owner ! --uid-owner 0 -j REJECT"
    );
    assert_eq!(control_guard_rule("-D", "10.7.0.0/16")[2], "-D");
}

// runsc runs in the Linux daemon: its paths are Linux paths.
#[cfg(unix)]
#[test]
fn runsc_runs_and_restores_in_the_foreground() {
    let sp = spec();
    let g = [
        "--root=/run/propel/instances/ins_1/runsc",
        "--platform=systrap",
        "--network=sandbox",
        "--overlay2=root:memory",
    ];
    assert_eq!(global_args(&sp.state_dir()), g);
    assert_eq!(
        sp.bundle_dir(),
        PathBuf::from("/run/propel/instances/ins_1/bundle")
    );
    let run = sp.run_args();
    assert_eq!(&run[..4], g);
    assert_eq!(
        &run[4..],
        ["run", "--bundle=/run/propel/instances/ins_1/bundle", "ins_1"]
    );
    let restore = sp.restore_args(Path::new("/run/propel/shm/gvisor/ins_1"));
    assert_eq!(
        &restore[4..],
        [
            "restore",
            "--bundle=/run/propel/instances/ins_1/bundle",
            "--image-path=/run/propel/shm/gvisor/ins_1",
            "--background=false",
            "ins_1"
        ]
    );
    // Never detached: the sandbox must die with its runsc.
    assert!(!run.iter().chain(&restore).any(|a| a.contains("detach")));
    let st = sp.state_dir();
    assert_eq!(&pause_args(&st, "ins_1")[4..], ["pause", "ins_1"]);
    let ck = checkpoint_args(&st, "ins_1", Path::new("/s"));
    assert_eq!(
        &ck[4..],
        ["checkpoint", "--compression=none", "--image-path=/s", "ins_1"]
    );
    assert!(!ck.iter().any(|a| a.contains("leave-running")));
    assert_eq!(&delete_args(&st, "ins_1")[4..], ["delete", "--force", "ins_1"]);
}

// runsc runs in the Linux daemon: its paths are Linux paths.
#[cfg(unix)]
#[test]
fn the_oci_config_runs_the_guest_init_in_the_slots_sandbox() {
    let c = spec().oci_config();
    assert_eq!(c["process"]["args"], json!(["/sbin/propel-guest-init"]));
    let env: Vec<&str> = c["process"]["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(env.contains(&"PROPEL_MODE=run-gvisor"), "{env:?}");
    let caps = &c["process"]["capabilities"]["effective"];
    for cap in ["CAP_DAC_OVERRIDE", "CAP_SYS_PTRACE", "CAP_NET_BIND_SERVICE"] {
        assert!(caps.as_array().unwrap().contains(&json!(cap)), "{cap}");
    }
    assert_eq!(c["process"]["rlimits"][0]["hard"], NOFILE);
    // The root is writable inside, its writes in the memory overlay.
    assert_eq!(
        c["root"],
        json!({"path": "/var/lib/propel/runtime/gvisor/roots/r-1", "readonly": false})
    );
    assert_eq!(c["hostname"], guest::GUEST_HOSTNAME);
    let ns = c["linux"]["namespaces"].as_array().unwrap();
    assert!(ns.contains(&json!({"type": "network", "path": "/run/netns/propel-g3"})));
    assert_eq!(c["linux"]["resources"]["memory"]["limit"], 2048u64 << 20);
    assert_eq!(
        c["linux"]["resources"]["cpu"],
        json!({"quota": 200_000, "period": 100_000})
    );
    let mounts = c["mounts"].as_array().unwrap();
    let dst: Vec<&str> = mounts
        .iter()
        .map(|m| m["destination"].as_str().unwrap())
        .collect();
    assert_eq!(dst, ["/proc", "/dev", "/sys", "/run", "/tmp"]);
    assert_eq!(
        mounts[3]["options"],
        json!(["nosuid", "nodev", "size=256m", "mode=0755"])
    );
    assert_eq!(
        mounts[4]["options"],
        json!(["nosuid", "nodev", "size=64m", "mode=1777"])
    );
    // No cgroup of the instance's: runsc picks its own.
    assert!(c["linux"].get("cgroupsPath").is_none());
}

#[test]
fn a_bake_binds_its_server_dir_and_joins_the_instance_cgroup() {
    let sp = SandboxSpec {
        server_bind: Some("/var/lib/propel/images/x.ext4.d".into()),
        mode: GuestMode::Bake,
        vcpus: 0,
        cgroup: Some("/sys/fs/cgroup/propel/instances/bld-1".into()),
        ..spec()
    };
    let c = sp.oci_config();
    let env = c["process"]["env"].as_array().unwrap();
    assert!(env.contains(&json!("PROPEL_MODE=bake-gvisor")));
    let last = c["mounts"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        last,
        json!({"destination": "/srv/server", "type": "bind",
               "source": "/var/lib/propel/images/x.ext4.d", "options": ["rbind", "rw"]})
    );
    // At least one CPU's quota.
    assert_eq!(c["linux"]["resources"]["cpu"]["quota"], 100_000);
    assert_eq!(c["linux"]["cgroupsPath"], "/propel/instances/bld-1");
    // A cgroup outside the cgroup2 mount is not passed on.
    let c = SandboxSpec {
        cgroup: Some("/elsewhere/x".into()),
        ..spec()
    }
    .oci_config();
    assert!(c["linux"].get("cgroupsPath").is_none());
    // Durable mode has no gVisor variant: it runs as run mode would.
    let c = SandboxSpec {
        mode: GuestMode::Durable,
        ..spec()
    }
    .oci_config();
    assert!(
        c["process"]["env"]
            .as_array()
            .unwrap()
            .contains(&json!("PROPEL_MODE=run-gvisor"))
    );
}

#[test]
fn runscs_null_netns_mounts_are_found_deepest_first() {
    let mi = "\
36 25 0:4 net:[4026532999] /run/propel/instances/ins_1/runsc/null-netns rw shared:5 - nsfs nsfs rw
37 25 0:4 net:[4026533000] /run/propel/instances/ins_2/runsc/sub/null-netns rw shared:5 - nsfs nsfs rw
38 25 0:4 net:[4026533000] /run/propel/instances/ins_2/runsc/sub/null-netns rw shared:5 - nsfs nsfs rw
39 25 0:4 net:[4026533001] /run/netns/propel-g0 rw shared:5 - nsfs nsfs rw
40 25 0:4 net:[4026533002] /elsewhere/null-netns rw shared:5 - nsfs nsfs rw
41 25 0:4 net:[4026533003] /run/propel/instances/ins\\0403/runsc/null-netns rw - nsfs nsfs rw
short line
";
    assert_eq!(
        null_netns_mounts(mi, Path::new("/run/propel/instances")),
        [
            PathBuf::from("/run/propel/instances/ins_2/runsc/sub/null-netns"),
            PathBuf::from("/run/propel/instances/ins_1/runsc/null-netns"),
            PathBuf::from("/run/propel/instances/ins 3/runsc/null-netns"),
        ]
    );
    assert!(null_netns_mounts(mi, Path::new("/nowhere")).is_empty());
}

#[test]
fn only_propel_g_with_a_number_is_an_inner_netns() {
    assert_eq!(
        inner_netns_names([
            "propel-g0",
            "propel-g12",
            "propel-s0",
            "propel-g",
            "propel-gx",
            "propel-g1a",
            "other"
        ]),
        ["propel-g0", "propel-g12"]
    );
}

#[test]
fn the_summaries_say_what_the_backend_costs() {
    assert_eq!(
        SUMMARY,
        "no KVM: gVisor (no page sharing, ~1.5 GiB per Paper instance)"
    );
    assert!(FORCED.contains("--backend gvisor"));
}

#[cfg(target_os = "linux")]
#[test]
fn the_cgroup_mount_is_the_instance_cgroups() {
    assert_eq!(CGROUP_FS, crate::fc::cgroup::CGROUP_ROOT);
}

#[test]
fn only_port_52_exposes_the_control_server() {
    assert!(exposes_control([25575u16, 52].into_iter()));
    assert!(!exposes_control([25575u16, 8100, 53].into_iter()));
    assert!(!exposes_control(std::iter::empty()));
}

#[cfg(unix)]
fn launch() -> propel_proto::guest::LaunchConfig {
    let mut c = propel_proto::guest::LaunchConfig::new(vec!["-Xms1G".into(), "-Xmx1G".into()]);
    c.vm.run_mib = 77;
    c.vm.tmp_mib = 33;
    c
}

#[cfg(unix)]
fn launch_tree(base: &Path) -> PathBuf {
    let launch = launch();
    let p = base.join("srv/server").join(propel_proto::guest::LAUNCH_PATH);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, serde_json::to_vec(&launch).unwrap()).unwrap();
    p
}

#[cfg(unix)]
#[test]
fn launch_json_is_read_from_a_root_without_following_a_link() {
    let d = tempfile::tempdir().unwrap();
    let srv = Path::new("srv/server");
    let p = launch_tree(d.path());
    let want = launch();
    let got = read_launch(d.path(), srv).unwrap();
    assert_eq!(
        (got.vm.run_mib, got.vm.tmp_mib),
        (want.vm.run_mib, want.vm.tmp_mib)
    );
    // A server dir read directly (a bake's scratch).
    let got = read_launch(&d.path().join("srv/server"), Path::new("")).unwrap();
    assert_eq!(got.vm.run_mib, want.vm.run_mib);

    // The guest made it a link (to a device, or any host file): refused, never followed.
    std::fs::remove_file(&p).unwrap();
    std::os::unix::fs::symlink("/dev/zero", &p).unwrap();
    let e = read_launch(d.path(), srv).unwrap_err();
    assert!(e.to_string().contains("symlink"), "{e}");
    // A link higher up too.
    std::fs::remove_file(&p).unwrap();
    let real = d.path().join("elsewhere");
    std::fs::rename(d.path().join("srv/server/.propel"), &real).unwrap();
    std::os::unix::fs::symlink(&real, d.path().join("srv/server/.propel")).unwrap();
    let e = read_launch(d.path(), srv).unwrap_err();
    assert!(e.to_string().contains("symlink"), "{e}");
    std::fs::remove_file(d.path().join("srv/server/.propel")).unwrap();

    // Not a regular file, or too big: refused before reading.
    std::fs::create_dir_all(&p).unwrap();
    let e = read_launch(d.path(), srv).unwrap_err();
    assert!(e.to_string().contains("not a regular file"), "{e}");
    std::fs::remove_dir(&p).unwrap();
    let f = std::fs::File::create(&p).unwrap();
    f.set_len(LAUNCH_MAX + 1).unwrap();
    let e = read_launch(d.path(), srv).unwrap_err();
    assert!(e.to_string().contains("not a regular file of at most"), "{e}");
    // Missing, or not JSON: the path names it.
    std::fs::write(&p, b"{").unwrap();
    let e = read_launch(d.path(), srv).unwrap_err();
    assert!(e.to_string().contains("launch.json"), "{e}");
    std::fs::remove_file(&p).unwrap();
    let e = read_launch(d.path(), srv).unwrap_err();
    assert!(e.to_string().contains("launch.json"), "{e}");
}
