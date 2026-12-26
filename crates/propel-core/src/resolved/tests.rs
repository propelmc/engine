use super::*;
use crate::recipe::tests::spec_example;

const PAPER: &str = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364";

fn sha(n: u8) -> Sha256Hex {
    Sha256Hex([n; 32])
}

fn resolution() -> Resolution {
    Resolution {
        plugins: vec![
            ResolvedFile {
                dest: "plugins/LuckPerms-Bukkit-5.5.71.jar".into(),
                sha256: sha(1),
            },
            ResolvedFile {
                dest: "plugins/Foo-1.2.jar".into(),
                sha256: sha(2),
            },
            ResolvedFile {
                dest: "plugins/my-plugin.jar".into(),
                sha256: sha(3),
            },
        ],
        files: vec![ResolvedFile {
            dest: "plugins/LuckPerms/config.yml".into(),
            sha256: sha(4),
        }],
        world: Some(sha(5)),
        ..Resolution::paper(273, PAPER.parse().unwrap())
    }
}

/// Resolves `text` with [`resolution`]'s digests, the file digest keyed by the recipe's own dest.
pub(crate) fn resolved(text: &str) -> ResolvedRecipe {
    let recipe = Recipe::from_toml(text, None).unwrap();
    let mut res = resolution();
    for (f, r) in recipe.files.iter().zip(&mut res.files) {
        r.dest = normalize_dest(&f.dest).unwrap();
    }
    ResolvedRecipe::new(&recipe, &res).unwrap()
}

/// The spec example's hash, pinned. If this changes, every existing snapshot's `recipe_hash`
/// changes with it: that is a schema change and must be deliberate.
const GOLDEN_RECIPE_HASH: &str = "sha256:32dfbd6b035a3f4134251b29ff72835ebf72fe0c33b40a7afe2df470f3defec3";

#[test]
fn recipe_hash_is_pinned_for_the_spec_example() {
    assert_eq!(
        resolved(&spec_example()).recipe_hash().to_string(),
        GOLDEN_RECIPE_HASH
    );
}

#[test]
fn recipe_hash_ignores_toml_formatting_key_order_and_comments() {
    let a = resolved(&spec_example());
    // Same recipe: keys reordered within tables, tables reordered, comments/whitespace removed,
    // inline-table vs array-of-tables spelling for warmup.
    let b = resolved(&format!(
        r#"schema=1
[snapshot]
debug_exec=true
max_age="7d"
prep=true
warmup_join=true
settle="3s"
ready="slp"
[[snapshot.warmup]]
timeout="10s"
expect="successfully created"
line="lp creategroup base"

[network]
dns=["1.1.1.1"]
egress="none"
ports=[8123]

[java]
args=[]
heap="1G"

[vm]
tmp_mib=256
run_mib=768
vcpus=2
memory_mib=2048

[world]
path="fixtures/world"

[[files]]
dest="plugins/LuckPerms/config.yml"
src="test/LuckPerms/config.yml"

[[plugins]]
path="build/libs/my-plugin.jar"
source="path"
[[plugins]]
sha256="{PAPER}"
url="https://example.org/Foo-1.2.jar"
source="url"
[[plugins]]
version="5.5.71"
project="luckperms"
source="modrinth"

[server]
eula=true
sha256="{PAPER}"
type="paper@26.3#273"
properties={{ "view-distance"=6, "online-mode"=false }}
"#
    ));
    assert_eq!(a.recipe_hash(), b.recipe_hash());
}

#[test]
fn recipe_hash_ignores_whether_a_file_is_only_for_where_it_is_missing() {
    let dest = "dest = \"plugins/LuckPerms/config.yml\"";
    let text = spec_example();
    assert!(text.contains(dest));
    let seeded = resolved(&text.replace(dest, &format!("{dest}\nif_missing = true")));
    assert_eq!(resolved(&text).recipe_hash(), seeded.recipe_hash());
}

#[test]
fn recipe_hash_ignores_the_dev_table() {
    let with = format!("{}\n{}", spec_example(), crate::recipe::tests::DEV);
    assert_eq!(resolved(&with).recipe_hash().to_string(), GOLDEN_RECIPE_HASH);
}

#[test]
fn recipe_hash_ignores_name_and_input_declaration_order() {
    let a = resolved(&spec_example());
    let renamed = resolved(&spec_example().replace("name   = \"lp-demo\"", "name = \"other\""));
    assert_eq!(a.recipe_hash(), renamed.recipe_hash());
    let mut res = resolution();
    res.plugins.reverse();
    let shuffled = ResolvedRecipe::new(&Recipe::from_toml(&spec_example(), None).unwrap(), &res).unwrap();
    assert_eq!(a.recipe_hash(), shuffled.recipe_hash());
}

#[test]
fn recipe_hash_changes_with_every_server_relevant_input() {
    let base = resolved(&spec_example()).recipe_hash();
    let variants = [
        spec_example().replace("\"view-distance\" = 6", "\"view-distance\" = 7"),
        spec_example().replace("memory_mib = 2048", "memory_mib = 4096"),
        spec_example().replace("vcpus      = 2", "vcpus = 4"),
        spec_example().replace("run_mib    = 768", "run_mib = 512"),
        spec_example().replace("heap = \"1G\"", "heap = \"768M\""),
        spec_example().replace("args = []", "args = [\"-Dfoo=1\"]"),
        spec_example().replace("ports  = [8123]", "ports = [8124]"),
        spec_example().replace("egress = \"none\"", "egress = \"nat\""),
        spec_example().replace("settle   = \"3s\"", "settle = \"21s\""),
        spec_example().replace("warmup_join = true", "warmup_join = false"),
        spec_example().replace("prep     = true", "prep = false"),
        spec_example().replace("max_age  = \"7d\"", "max_age = \"1d\""),
        spec_example().replace("debug_exec = true", "debug_exec = false"),
        spec_example().replace("debug_exec = true", "debug_exec = true\nbake = true"),
        spec_example().replace("debug_exec = true", "debug_exec = true\nbake = false"),
        spec_example().replace("ready    = \"slp\"", "ready = \"log:Done\""),
        spec_example().replace("lp creategroup base", "lp creategroup other"),
        spec_example().replace(
            "dest = \"plugins/LuckPerms/config.yml\"",
            "dest = \"plugins/LuckPerms/other.yml\"",
        ),
    ];
    for (i, text) in variants.iter().enumerate() {
        assert_ne!(
            resolved(text).recipe_hash(),
            base,
            "variant {i} should change the hash"
        );
    }
    let mut res = resolution();
    res.plugins[0].sha256 = sha(9);
    let changed = ResolvedRecipe::new(&Recipe::from_toml(&spec_example(), None).unwrap(), &res).unwrap();
    assert_ne!(changed.recipe_hash(), base);
}

/// Left out, `true` and `false` are three different answers; a recipe without it hashes as it did
/// before there was one.
#[test]
fn bake_is_left_out_asked_for_or_refused() {
    for (line, bake) in [
        ("", None),
        ("\nbake = true", Some(true)),
        ("\nbake = false", Some(false)),
    ] {
        let r = resolved(&spec_example().replace("debug_exec = true", &format!("debug_exec = true{line}")));
        assert_eq!(r.snapshot.bake, bake, "{line:?}");
        // Its plugins' first start has egress, unless the recipe says that they need none.
        assert_eq!(r.plugins_want_egress(), bake != Some(false));
        let json = String::from_utf8(r.canonical_json()).unwrap();
        let written = bake.map(|b| format!("\"bake\":{b}"));
        assert_eq!(json.contains("\"bake\""), written.is_some(), "{json}");
        assert!(written.is_none_or(|w| json.contains(&w)), "{json}");
        assert_eq!(
            serde_json::from_str::<ResolvedRecipe>(&json).unwrap(),
            recorded(r)
        );
    }
}

#[test]
fn dns_is_ignored_offline_and_defaulted_for_nat() {
    let offline = resolved(&spec_example());
    assert!(offline.network.dns.is_empty());
    let no_dns = resolved(&spec_example().replace("dns    = [\"1.1.1.1\"]", ""));
    assert_eq!(offline.recipe_hash(), no_dns.recipe_hash());
    let nat = resolved(
        &spec_example()
            .replace("egress = \"none\"", "egress = \"nat\"")
            .replace("dns    = [\"1.1.1.1\"]", ""),
    );
    assert_eq!(nat.network.dns, vec!["1.1.1.1"]);
    let nat9 = resolved(
        &spec_example()
            .replace("egress = \"none\"", "egress = \"nat\"")
            .replace("1.1.1.1", "9.9.9.9"),
    );
    assert_eq!(nat9.network.dns, vec!["9.9.9.9"]);
}

#[test]
fn derives_the_exact_jvm_args_and_defaults() {
    let r = resolved(&spec_example());
    assert_eq!(
        r.java.args,
        [
            "-Xms1G",
            "-Xmx1G",
            "-XX:+UseG1GC",
            "-javaagent:/opt/propel/propel-guard-agent.jar",
            "-javaagent:/opt/propel/propel-renew-agent.jar=/run/propel-renew.sock",
            "-javaagent:/opt/propel/propel-load-agent.jar=/run/propel-load.sock",
            "-Dsun.net.inetaddr.ttl=0",
            "-Djava.security.properties=/opt/propel/java.security.override",
            "-DPaper.WorkerThreadCount=3",
            "-XX:CICompilerCount=2",
            "-XX:-G1UseAdaptiveIHOP",
            "-XX:InitiatingHeapOccupancyPercent=85",
            "-XX:MaxNewSize=128M"
        ]
    );
    assert!(
        !r.java.args.iter().any(|a| a.contains("negative.ttl")),
        "silently ignored flag [B]"
    );
    assert_eq!(r.properties["white-list"], PropertyValue::Bool(false));
    assert_eq!(r.properties["enable-rcon"], PropertyValue::Bool(false));
    assert_eq!(r.properties["view-distance"], PropertyValue::Int(6));
    assert_eq!(r.snapshot.settle_ms, 3_000);
    assert!(r.snapshot.warmup_join);
    assert_eq!(r.snapshot.max_age_s, 604_800);
    assert_eq!(r.snapshot.warmup[0].timeout_ms, 10_000);
    assert_eq!(r.server.build, Some(273));
    let roles: Vec<_> = r.artifacts.iter().map(|a| (a.role, a.dest.as_str())).collect();
    assert_eq!(
        roles,
        [
            (ArtifactRole::ServerJar, "paper.jar"),
            (ArtifactRole::Plugin, "plugins/Foo-1.2.jar"),
            (ArtifactRole::Plugin, "plugins/LuckPerms-Bukkit-5.5.71.jar"),
            (ArtifactRole::File, "plugins/LuckPerms/config.yml"),
            (ArtifactRole::Plugin, "plugins/my-plugin.jar"),
            (ArtifactRole::World, "world"),
        ]
    );
    let extra = jvm_args(
        GuestServer::Fabric,
        BackendId::Firecracker,
        3072,
        2,
        1536,
        &["-Da=b".into()],
    );
    assert_eq!(&extra[..2], ["-Xms1536M", "-Xmx1536M"]);
    assert_eq!(extra.last().unwrap(), "-Da=b");
    // Only who can load plugins late has the agent for it.
    for (server, has) in [
        (GuestServer::Paper, true),
        (GuestServer::Purpur, true),
        (GuestServer::Folia, false),
        (GuestServer::Fabric, false),
        (GuestServer::Vanilla, false),
        (GuestServer::Velocity, false),
    ] {
        let args = jvm_args(server, BackendId::Firecracker, 2048, 2, 1024, &[]);
        let agent = |name: &str| args.iter().any(|a| a.contains(name));
        assert!(agent("propel-guard-agent") && agent("propel-renew-agent"));
        assert_eq!(agent("propel-load-agent"), has, "{server:?}");
    }
}

#[test]
fn a_server_gets_a_chunk_worker_for_each_cpu_but_one() {
    for (vcpus, workers) in [(1, 3), (4, 3), (6, 5)] {
        let want = format!("-DPaper.WorkerThreadCount={workers}");
        for backend in [BackendId::Firecracker, BackendId::Hvf] {
            assert!(jvm_args(GuestServer::Paper, backend, 2048, vcpus, 1024, &[]).contains(&want));
        }
    }
}

#[test]
fn up_to_4_cpus_the_jvm_compiles_with_2_threads() {
    let on = |vcpus, extra: &[String]| {
        let args = jvm_args(
            GuestServer::Paper,
            BackendId::Firecracker,
            2048,
            vcpus,
            1024,
            extra,
        );
        let mine = args.into_iter().filter(|a| a.starts_with("-XX:CICompilerCount="));
        mine.collect::<Vec<_>>()
    };
    for vcpus in [1, 2, 4] {
        assert_eq!(on(vcpus, &[]), ["-XX:CICompilerCount=2"], "{vcpus}");
    }
    assert!(on(5, &[]).is_empty(), "the JVM's own choice");
    let own = "-XX:CICompilerCount=3".to_owned();
    assert_eq!(
        on(4, std::slice::from_ref(&own)).last(),
        Some(&own),
        "the recipe's comes last"
    );
}

#[test]
fn a_server_on_macos_starts_small_and_gives_back() {
    let on = |backend, heap| jvm_args(GuestServer::Paper, backend, 2 * heap, 2, heap, &["-Da=b".into()]);
    assert_eq!(on(BackendId::Gvisor, 1024), on(BackendId::Firecracker, 1024));
    for (heap, start, new) in [
        (1024, "-Xms192M", "-XX:MaxNewSize=128M"),
        (8192, "-Xms192M", "-XX:MaxNewSize=1G"),
    ] {
        let a = on(BackendId::Hvf, heap);
        assert_eq!(a[0], start);
        assert_eq!(a[1], format!("-Xmx{}", crate::recipe::MemSize { mib: heap }));
        for a in [&a, &on(BackendId::Firecracker, heap)] {
            assert!(a.iter().any(|a| a == new), "{a:?}");
        }
        // The recipe's come last: they win.
        assert_eq!(a.last().unwrap(), "-Da=b");
    }
    let tiny = jvm_args(GuestServer::Paper, BackendId::Hvf, 512, 2, 128, &[]);
    assert_eq!(tiny[..2], ["-Xms128M", "-Xmx128M"]);
    let text = spec_example();
    let recipe = Recipe::from_toml(&text, None).unwrap();
    let mac = ResolvedRecipe::new_on(BackendId::Hvf, &recipe, &resolution()).unwrap();
    let linux = resolved(&text);
    assert_eq!(mac.java.heap_mib, linux.java.heap_mib);
    assert_ne!(mac.recipe_hash(), linux.recipe_hash(), "another snapshot");
}

#[test]
fn a_small_server_gives_back_everywhere() {
    let on = |server, backend, memory| {
        let heap = crate::recipe::default_heap_mib(server, memory);
        jvm_args(server, backend, memory, 4, heap, &[])
    };
    let (fc, mac) = (BackendId::Firecracker, BackendId::Hvf);
    let compact = "-XX:+UseCompactObjectHeaders".to_owned();
    for (memory, small) in [(1024, true), (1280, true), (1536, false), (2048, false)] {
        for server in [GuestServer::Paper, GuestServer::Fabric] {
            let same = on(server, fc, memory) == on(server, mac, memory);
            assert_eq!(same, small, "{memory} {server:?}");
            assert_eq!(
                on(server, mac, memory).contains(&compact),
                small,
                "{memory} {server:?}"
            );
        }
    }
    assert_eq!(on(GuestServer::Paper, fc, 1024)[..2], ["-Xms192M", "-Xmx480M"]);
    let proxy = on(GuestServer::Velocity, fc, 1024);
    assert_eq!(proxy[..2], ["-Xms512M", "-Xmx512M"], "a proxy has room enough");
}

#[test]
#[cfg(target_os = "macos")]
fn a_server_larger_than_a_vm_on_macos_can_be_is_refused_before_its_build() {
    let mut recipe = Recipe::from_toml(&spec_example(), None).unwrap();
    let on = |backend, recipe: &Recipe| ResolvedRecipe::new_on(backend, recipe, &resolution());
    recipe.vm.memory_mib = 62 << 10;
    on(BackendId::Hvf, &recipe).unwrap();
    recipe.vm.memory_mib += 2;
    on(BackendId::Firecracker, &recipe).unwrap();
    let e = on(BackendId::Hvf, &recipe).unwrap_err().to_string();
    assert!(e.contains("up to 63488 MiB, not 63490"), "{e}");
}

#[test]
fn a_server_with_more_cpus_than_firecracker_gives_is_refused_before_its_build() {
    let mut recipe = Recipe::from_toml(&spec_example(), None).unwrap();
    let on = |backend, recipe: &Recipe| ResolvedRecipe::new_on(backend, recipe, &resolution());
    recipe.vm.vcpus = 32;
    on(BackendId::Firecracker, &recipe).unwrap();
    recipe.vm.vcpus = 33;
    on(BackendId::Hvf, &recipe).unwrap();
    let e = on(BackendId::Firecracker, &recipe).unwrap_err().to_string();
    assert!(e.contains("up to 32 CPUs, not 33"), "{e}");
}

#[test]
fn world_dest_follows_level_name_and_log_ready_is_kept() {
    let text = spec_example()
        .replace(
            "\"view-distance\" = 6",
            "\"view-distance\" = 6\n\"level-name\" = \"arena\"",
        )
        .replace("ready    = \"slp\"", "ready = \"log:Done \\\\(\"");
    let r = resolved(&text);
    assert!(
        r.artifacts
            .iter()
            .any(|a| a.role == ArtifactRole::World && a.dest == "arena")
    );
    assert_eq!(r.snapshot.ready.to_string(), "log:Done \\(");
}

#[test]
fn canonical_json_round_trips_and_hashes_to_the_recipe_hash() {
    let r = resolved(&spec_example());
    let bytes = r.canonical_json();
    assert_eq!(crate::digest::Digest::of(&bytes), r.recipe_hash());
    let back: ResolvedRecipe = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(back, recorded(r));
    assert!(
        !String::from_utf8(bytes).unwrap().contains("lp-demo"),
        "name is not part of the hash"
    );
}

/// A `[[files]]` dest is hashed in its normalized spelling, and its digest is found by dest,
/// never by position.
#[test]
fn file_dests_are_normalized_and_matched_by_name() {
    let base = resolved(&spec_example()).recipe_hash();
    let respelled = spec_example().replace(
        "dest = \"plugins/LuckPerms/config.yml\"",
        "dest = \"./plugins//LuckPerms/config.yml\"",
    );
    assert_eq!(resolved(&respelled).recipe_hash(), base);
    let recipe = Recipe::from_toml(&spec_example(), None).unwrap();
    let mut res = resolution();
    res.files[0].dest = "plugins/LuckPerms/other.yml".into();
    let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
    assert!(
        e.to_string()
            .contains("no digest for [[files]] dest \"plugins/LuckPerms/config.yml\""),
        "{e}"
    );
    res.files.push(res.files[0].clone());
    let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
    assert!(e.to_string().contains("2 file digests for 1"), "{e}");
}

#[test]
fn resolution_must_agree_with_the_recipe() {
    let recipe = Recipe::from_toml(&spec_example(), None).unwrap();
    let cases: Vec<(Resolution, &str)> = vec![
        (
            {
                let mut r = resolution();
                r.server.build = Some(274);
                r
            },
            "recipe pins build 273, resolution found Some(274)",
        ),
        (
            {
                let mut r = resolution();
                r.server.sha256 = sha(7);
                r
            },
            "server.sha256: recipe pins",
        ),
        (
            Resolution {
                files: vec![],
                ..resolution()
            },
            "file digests",
        ),
        (
            Resolution {
                world: None,
                ..resolution()
            },
            "world digest",
        ),
        (
            Resolution {
                plugins: vec![ResolvedFile {
                    dest: "mods/x.jar".into(),
                    sha256: sha(1),
                }],
                ..resolution()
            },
            "must be plugins/<file>",
        ),
        (
            Resolution {
                plugins: vec![ResolvedFile {
                    dest: "plugins/a/b.jar".into(),
                    sha256: sha(1),
                }],
                ..resolution()
            },
            "must be plugins/<file>",
        ),
        (
            Resolution {
                plugins: vec![
                    ResolvedFile {
                        dest: "plugins/x.jar".into(),
                        sha256: sha(1),
                    },
                    ResolvedFile {
                        dest: "plugins/x.jar".into(),
                        sha256: sha(2),
                    },
                ],
                ..resolution()
            },
            "two inputs write \"plugins/x.jar\"",
        ),
    ];
    for (res, needle) in cases {
        let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    }
    let invalid = Recipe::from_toml(&spec_example().replace("schema = 1", "schema = 3"), None).unwrap();
    assert!(ResolvedRecipe::new(&invalid, &resolution()).is_err());
    // A latest-stable recipe accepts whatever build resolution found.
    let latest = Recipe::from_toml(
        &spec_example()
            .replace("paper@26.3#273", "paper@26.3")
            .replace(&format!("sha256  = \"{PAPER}\""), ""),
        None,
    )
    .unwrap();
    let r = ResolvedRecipe::new(&latest, &{
        let mut r = resolution();
        r.server.build = Some(280);
        r.server.sha256 = sha(8);
        r
    })
    .unwrap();
    assert_eq!((r.server.build, r.server.sha256), (Some(280), sha(8)));
}

/// Readable companion to `GOLDEN_RECIPE_HASH`: the resolved spec example, pretty-printed. A diff
/// here shows exactly which field moved when the hash changes.
#[test]
fn resolved_spec_example_matches_the_committed_golden_file() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/resolved-recipe-v1.json");
    let mut bytes = serde_json::to_vec_pretty(&resolved(&spec_example())).unwrap();
    bytes.push(b'\n');
    if std::env::var_os("PROPEL_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    let golden =
        std::fs::read_to_string(&path).expect("golden file (regenerate with PROPEL_UPDATE_GOLDEN=1)");
    assert_eq!(String::from_utf8(bytes).unwrap(), golden);
    let back: ResolvedRecipe = serde_json::from_str(&golden).unwrap();
    assert_eq!(back.recipe_hash().to_string(), GOLDEN_RECIPE_HASH);
}

/// `r` as a store keeps it: without what isn't in the hash.
fn recorded(mut r: ResolvedRecipe) -> ResolvedRecipe {
    r.snapshot.warmup_join_required = false;
    r
}

/// Whether the recipe says it itself or leaves it to the default is no other server: snapshots built before that made
/// a difference stay good.
#[test]
fn who_turned_the_warmup_join_on_is_in_no_hash() {
    let said = resolved(&spec_example());
    let unsaid = resolved(&spec_example().replace("warmup_join = true", ""));
    let off = resolved(&spec_example().replace("warmup_join = true", "warmup_join = false"));
    let of = |r: &ResolvedRecipe| (r.snapshot.warmup_join, r.snapshot.warmup_join_required);
    assert_eq!(
        [of(&said), of(&unsaid), of(&off)],
        [(true, true), (true, false), (false, false)]
    );
    assert_eq!(said.canonical_json(), unsaid.canonical_json());
    assert_eq!(said.recipe_hash(), unsaid.recipe_hash());
}

#[test]
fn the_launch_config_carries_args_network_tmpfs_and_debug_exec() {
    let r = resolved(&spec_example());
    let l = r.launch_config();
    l.validate().unwrap();
    assert_eq!(l.java.args, r.java.args);
    assert_eq!(l.network.egress, LaunchEgress::None);
    assert!(l.network.dns.is_empty(), "offline: no nameservers");
    assert_eq!((l.vm.run_mib, l.vm.tmp_mib), (768, 256));
    assert!(l.debug_exec);
    let nat = resolved(
        &spec_example()
            .replace("egress = \"none\"", "egress = \"nat\"")
            .replace("debug_exec = true", "debug_exec = false"),
    )
    .launch_config();
    assert_eq!(nat.network.egress, LaunchEgress::Nat);
    assert_eq!(
        nat.network.dns,
        ["1.1.1.1".parse::<std::net::Ipv4Addr>().unwrap()]
    );
    assert!(!nat.debug_exec);
}

#[test]
fn a_recipe_has_one_world_whatever_its_plugins() {
    // The example has a plugin and a file for it in `plugins/`; without them the bake runs offline.
    let full = resolved(&spec_example());
    let bare = full.without_plugins();
    assert!(bare.artifacts.len() + 1 < full.artifacts.len());
    assert!(!bare.artifacts.iter().any(|a| a.dest.starts_with("plugins/")));
    assert_eq!(bare.world_content(), full.world_content());
    // Nor does it change with what a world has nothing to do with.
    for (from, to) in [
        ("heap = \"1G\"", "heap = \"768M\""),
        ("memory_mib = 2048", "memory_mib = 4096"),
        ("egress = \"none\"", "egress = \"nat\""),
    ] {
        let other = resolved(&spec_example().replace(from, to));
        assert_eq!(other.world_content(), full.world_content(), "{from} → {to}");
    }

    let other = resolved(&spec_example().replace("\"view-distance\" = 6", "\"view-distance\" = 8"));
    assert_ne!(other.world_content(), full.world_content(), "its properties");
    let mut other = full.clone();
    other.server.sha256 = sha(9);
    assert_ne!(other.world_content(), full.world_content(), "its server");
    let mut other = full.clone();
    other.artifacts.push(Artifact {
        role: ArtifactRole::File,
        dest: "world/datapacks/a.zip".into(),
        sha256: sha(9),
    });
    assert_ne!(other.world_content(), full.world_content(), "its files");
}

#[test]
fn the_bake_key_covers_the_image_content_and_the_assets_only() {
    let assets: Digest = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
    let other_assets: Digest = format!("sha256:{}", "cd".repeat(32)).parse().unwrap();
    let base = resolved(&spec_example());
    let key = base.bake_key(&assets);
    assert_ne!(key, base.bake_key(&other_assets), "assets_hash is in the key");
    assert_ne!(key, base.recipe_hash(), "the key is not the recipe hash");
    // Snapshot-only changes reuse the baked image…
    for (from, to) in [
        ("settle   = \"3s\"", "settle   = \"5s\""),
        ("warmup_join = true", "warmup_join = false"),
        ("ports  = [8123]", "ports  = [8123, 8124]"),
        ("vcpus      = 2", "vcpus      = 4"),
        ("max_age  = \"7d\"", "max_age  = \"1d\""),
        ("prep     = true", "prep     = false"),
        ("memory_mib = 2048", "memory_mib = 4096"),
    ] {
        let r = resolved(&spec_example().replace(from, to));
        assert_eq!(r.bake_key(&assets), key, "{from} → {to} must not re-bake");
        assert_ne!(r.recipe_hash(), base.recipe_hash(), "{from} → {to} re-snapshots");
    }
    // …anything inside the image re-bakes.
    for (from, to) in [
        ("heap = \"1G\"", "heap = \"768M\""),
        ("args = []", "args = [\"-Dx=1\"]"),
        ("vcpus      = 2", "vcpus      = 6"),
        ("egress = \"none\"", "egress = \"nat\""),
        ("\"view-distance\" = 6", "\"view-distance\" = 8"),
        ("run_mib    = 768", "run_mib    = 512"),
        ("debug_exec = true", "debug_exec = false"),
        ("sha256  = ", "\nsha256  = "),
    ] {
        let r = resolved(&spec_example().replace(from, to));
        if from == "sha256  = " {
            assert_eq!(r.bake_key(&assets), key, "formatting never re-bakes");
        } else {
            assert_ne!(r.bake_key(&assets), key, "{from} → {to} must re-bake");
        }
    }
    let mut res = resolution();
    res.plugins[0].sha256 = sha(9);
    let recipe = Recipe::from_toml(&spec_example(), None).unwrap();
    res.files[0].dest = "plugins/LuckPerms/config.yml".into();
    assert_ne!(
        ResolvedRecipe::new(&recipe, &res).unwrap().bake_key(&assets),
        key,
        "a different plugin jar re-bakes"
    );
}

#[test]
fn no_input_writes_into_another_or_onto_propels_files() {
    let art = |role, dest: &str| Artifact {
        role,
        dest: dest.into(),
        sha256: sha(1),
    };
    use ArtifactRole::*;
    let ok = [
        art(ServerJar, "paper.jar"),
        art(Plugin, "plugins/a.jar"),
        art(File, "plugins/A/config.yml"),
        art(World, "world"),
        art(File, "world-notes.txt"),
    ];
    assert_eq!(dest_conflict(&ok), None);
    for (set, needle) in [
        (
            vec![art(Plugin, "plugins/a.jar"), art(File, "plugins")],
            "\"plugins/a.jar\" (Plugin) is inside \"plugins\" (File)",
        ),
        (
            vec![art(World, "world"), art(File, "world/datapacks/x.zip")],
            "inside \"world\" (World)",
        ),
        (vec![art(File, "server.properties")], "is written by Propel"),
        (vec![art(File, ".propel/x")], "is written by Propel"),
    ] {
        let got = dest_conflict(&set).unwrap();
        assert!(got.contains(needle), "{needle}: {got}");
    }
    // Through ResolvedRecipe::new: a [[files]] entry inside the world is refused.
    let text = spec_example().replace(
        "dest = \"plugins/LuckPerms/config.yml\"",
        "dest = \"world/x.yml\"",
    );
    let recipe = Recipe::from_toml(&text, None).unwrap();
    let mut res = resolution();
    res.files[0].dest = "world/x.yml".into();
    let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
    assert!(
        e.to_string().contains("one input cannot write into another"),
        "{e}"
    );
}

#[test]
fn bukkit_yml_defaults_off_the_connection_throttle_unless_the_recipe_brings_one() {
    use crate::resolved::{BUKKIT_YML, DEFAULT_BUKKIT_YML};
    let assets: Digest = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
    let base = resolved(&spec_example());
    assert_eq!(
        base.default_files().into_iter().collect::<Vec<_>>(),
        [(BUKKIT_YML, DEFAULT_BUKKIT_YML.to_owned())]
    );
    assert!(DEFAULT_BUKKIT_YML.ends_with("settings:\n  connection-throttle: -1\n"));
    assert_eq!(base.server_content()["defaults"][BUKKIT_YML], DEFAULT_BUKKIT_YML);
    // A recipe's own bukkit.yml wins: no default, and a different image.
    let text = spec_example().replace(
        "dest = \"plugins/LuckPerms/config.yml\"",
        "dest = \"./bukkit.yml\"",
    );
    let own = resolved(&text);
    assert!(own.artifacts.iter().any(|a| a.dest == BUKKIT_YML));
    assert!(own.default_files().is_empty());
    assert_eq!(own.server_content()["defaults"], serde_json::json!({}));
    assert_ne!(own.bake_key(&assets), base.bake_key(&assets));
    // The defaults' digests are in the recipe hash (snapshots are found by it); none, none.
    assert_eq!(
        base.defaults,
        BTreeMap::from([(
            BUKKIT_YML.to_owned(),
            Sha256Hex::of(DEFAULT_BUKKIT_YML.as_bytes())
        )])
    );
    assert!(own.defaults.is_empty());
    assert!(
        !String::from_utf8(own.canonical_json())
            .unwrap()
            .contains("\"defaults\"")
    );
    let mut other = base.clone();
    other.defaults.insert(BUKKIT_YML.to_owned(), sha(9));
    assert_ne!(other.recipe_hash(), base.recipe_hash());
    // A recipe.json written before the field existed still parses (no defaults).
    let mut old: serde_json::Value = serde_json::from_slice(&own.canonical_json()).unwrap();
    old.as_object_mut().unwrap().remove("defaults");
    let back: ResolvedRecipe = serde_json::from_value(old).unwrap();
    assert_eq!(back.recipe_hash(), own.recipe_hash());
    // bukkit.yml can be replaced, never turned into a directory.
    let text = spec_example().replace(
        "dest = \"plugins/LuckPerms/config.yml\"",
        "dest = \"bukkit.yml/x.yml\"",
    );
    let recipe = Recipe::from_toml(&text, None).unwrap();
    let mut res = resolution();
    res.files[0].dest = "bukkit.yml/x.yml".into();
    let e = ResolvedRecipe::new(&recipe, &res).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
    assert!(
        e.to_string()
            .contains("\"bukkit.yml/x.yml\" (File) is inside \"bukkit.yml\", a file Propel writes"),
        "{e}"
    );
}

// ---- server variants ---------------------------------------------------------------------------

/// A resolution of `kind` `version` with jar `sha(10)` and nothing else.
fn bare(kind: ServerType, version: &str, build: Option<u32>) -> Resolution {
    let mut r = Resolution::paper(1, sha(10));
    r.server.kind = kind;
    r.server.version = version.into();
    r.server.build = build;
    r
}

fn variant(text: &str, res: &Resolution) -> Result<ResolvedRecipe> {
    ResolvedRecipe::new(&Recipe::from_toml(text, None).unwrap(), res)
}

const VELOCITY: &str = "[server]\ntype = \"velocity@3.5.1\"\n[server.velocity]\nmotd = \"<green>hi\"\n";

fn assets() -> Digest {
    format!("sha256:{}", "ab".repeat(32)).parse().unwrap()
}

#[test]
fn a_velocity_recipe_has_no_properties_and_a_generated_velocity_toml() {
    let res = bare(ServerType::Velocity, "3.5.1", Some(500));
    let r = variant(VELOCITY, &res).unwrap();
    assert!(r.properties.is_empty(), "a proxy has no server.properties");
    assert_eq!(r.server.kind, ServerType::Velocity);
    let v = r.velocity.as_ref().expect("velocity.toml as JSON");
    assert_eq!(v["motd"], "<green>hi");
    assert_eq!(v["online-mode"], false);
    assert_eq!(r.defaults.keys().collect::<Vec<_>>(), [VELOCITY_TOML]);
    let files = r.default_files();
    assert_eq!(files.keys().copied().collect::<Vec<_>>(), [VELOCITY_TOML]);
    assert_eq!(
        r.defaults[VELOCITY_TOML],
        Sha256Hex::of(files[VELOCITY_TOML].as_bytes())
    );
    assert!(
        files[VELOCITY_TOML].contains("<green>hi"),
        "{}",
        files[VELOCITY_TOML]
    );
    assert!(r.bake_offline(), "Velocity downloads nothing");
    let launch = r.launch_config();
    assert_eq!(launch.server, propel_proto::guest::GuestServer::Velocity);
    assert!(launch.java.server_args.is_empty(), "Velocity refuses --nogui");
    assert_eq!(launch.java_argv().last().map(String::as_str), Some("paper.jar"));
    assert_eq!(launch.network.bake, LaunchEgress::None);
    // The overrides are image content: they change both identities.
    let other = variant(&VELOCITY.replace("<green>hi", "bye"), &res).unwrap();
    assert_ne!(other.recipe_hash(), r.recipe_hash());
    assert_ne!(other.bake_key(&assets()), r.bake_key(&assets()));
    // The JSON shape round-trips with the velocity document in it.
    let back: ResolvedRecipe = serde_json::from_slice(&r.canonical_json()).unwrap();
    assert_eq!(back.recipe_hash(), r.recipe_hash());
    // A Minecraft server has none.
    let paper = resolved(&spec_example());
    assert!(paper.velocity.is_none());
    assert!(
        !String::from_utf8(paper.canonical_json())
            .unwrap()
            .contains("\"velocity\"")
    );
}

#[test]
fn a_forwarding_secret_is_an_artifact_only_with_its_recipe_file() {
    let text = format!("{VELOCITY}forwarding_secret_file = \"secret.txt\"\n");
    let mut res = bare(ServerType::Velocity, "3.5.1", Some(500));
    let e = variant(&text, &res).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::Internal);
    assert!(
        e.to_string()
            .contains("resolution forwarding secret does not match the recipe"),
        "{e}"
    );
    res.secret = Some(sha(11));
    let r = variant(&text, &res).unwrap();
    assert!(r.artifacts.contains(&Artifact {
        role: ArtifactRole::Secret,
        dest: FORWARDING_SECRET.into(),
        sha256: sha(11),
    }));
    let e = variant(VELOCITY, &res).unwrap_err();
    assert!(e.to_string().contains("forwarding secret does not match"), "{e}");
    // Another secret is another image.
    res.secret = Some(sha(12));
    assert_ne!(
        variant(&text, &res).unwrap().bake_key(&assets()),
        r.bake_key(&assets())
    );
    // Only the secret itself may land on forwarding.secret.
    let art = |role, dest: &str| Artifact {
        role,
        dest: dest.into(),
        sha256: sha(1),
    };
    assert_eq!(
        dest_conflict(&[art(ArtifactRole::Secret, FORWARDING_SECRET)]),
        None
    );
    for set in [
        [art(ArtifactRole::File, FORWARDING_SECRET)],
        [art(ArtifactRole::Seed, FORWARDING_SECRET)],
        [art(ArtifactRole::Secret, VELOCITY_TOML)],
    ] {
        let got = dest_conflict(&set).unwrap();
        assert!(got.contains("is written by Propel"), "{got}");
    }
}

#[test]
fn seeds_and_mods_are_artifacts_of_their_own() {
    // A Paperclip with its vanilla seed bakes offline; without, it may patch online.
    let mut res = bare(ServerType::Folia, "26.3", Some(30));
    let folia = "[server]\ntype = \"folia@26.3\"\neula = true\n";
    let unseeded = variant(folia, &res).unwrap();
    assert!(!unseeded.bake_offline());
    assert_eq!(unseeded.launch_config().network.bake, LaunchEgress::Nat);
    assert_eq!(
        unseeded.launch_config().server,
        propel_proto::guest::GuestServer::Folia
    );
    assert_eq!(unseeded.defaults.keys().collect::<Vec<_>>(), [BUKKIT_YML]);
    res.seeds.push(ResolvedFile {
        dest: "cache/mojang_26.3.jar".into(),
        sha256: sha(13),
    });
    let seeded = variant(folia, &res).unwrap();
    assert!(seeded.artifacts.contains(&Artifact {
        role: ArtifactRole::Seed,
        dest: "cache/mojang_26.3.jar".into(),
        sha256: sha(13),
    }));
    assert!(seeded.bake_offline());
    assert_eq!(seeded.launch_config().network.bake, LaunchEgress::None);
    assert_ne!(seeded.bake_key(&assets()), unseeded.bake_key(&assets()));

    // Fabric: mods under mods/, no bukkit.yml, an online bake.
    let fabric =
        "[server]\ntype = \"fabric@26.3+0.20.1\"\neula = true\nmods = [\"modrinth:lithium@0.15.0\"]\n";
    let mut res = bare(ServerType::Fabric, "26.3", None);
    res.server.loader = Some("0.20.1".into());
    res.mods.push(ResolvedFile {
        dest: "mods/lithium.jar".into(),
        sha256: sha(14),
    });
    let r = variant(fabric, &res).unwrap();
    assert!(r.artifacts.contains(&Artifact {
        role: ArtifactRole::Mod,
        dest: "mods/lithium.jar".into(),
        sha256: sha(14),
    }));
    assert!(
        r.defaults.is_empty() && r.default_files().is_empty(),
        "Fabric reads no bukkit.yml"
    );
    assert!(!r.bake_offline());
    let launch = r.launch_config();
    assert_eq!(launch.server, propel_proto::guest::GuestServer::Fabric);
    assert_eq!(launch.network.bake, LaunchEgress::Nat);
    for bad in ["mods/a/b.jar", "plugins/lithium.jar", "mods/"] {
        res.mods[0].dest = bad.into();
        let e = variant(fabric, &res).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::Internal);
        assert!(
            e.to_string()
                .contains(&format!("Mod dest {bad:?} must be mods/<file>")),
            "{e}"
        );
    }
}

#[test]
fn bake_offline_follows_the_server_type() {
    // A vanilla custom jar downloads nothing; a custom Paper jar unseeded may.
    let vanilla = variant(
        "[server]\ntype = \"vanilla\"\njar = \"v.jar\"\neula = true\n",
        &bare(ServerType::Vanilla, "", None),
    )
    .unwrap();
    assert!(vanilla.bake_offline());
    assert_eq!(
        vanilla.launch_config().server,
        propel_proto::guest::GuestServer::Vanilla
    );
    assert!(vanilla.defaults.is_empty(), "vanilla reads no bukkit.yml");
    let custom_paper = variant(
        "[server]\ntype = \"paper\"\njar = \"p.jar\"\neula = true\n",
        &bare(ServerType::Paper, "", None),
    )
    .unwrap();
    assert!(!custom_paper.bake_offline());
    assert_eq!(
        custom_paper.launch_config().server,
        propel_proto::guest::GuestServer::Paper
    );
    let mut purpur = variant(
        "[server]\ntype = \"purpur@26.3\"\neula = true\n",
        &bare(ServerType::Purpur, "26.3", Some(2662)),
    )
    .unwrap();
    assert!(!purpur.bake_offline());
    // A seeded Paperclip is offline until a plugin comes along: plugins fetch their libraries.
    purpur.artifacts.push(Artifact {
        role: ArtifactRole::Seed,
        dest: "cache/x.jar".into(),
        sha256: sha(1),
    });
    assert!(purpur.bake_offline());
    let plugin = Artifact {
        role: ArtifactRole::Plugin,
        dest: "plugins/lp.jar".into(),
        sha256: sha(2),
    };
    purpur.artifacts.push(plugin.clone());
    assert!(!purpur.bake_offline());
    purpur.artifacts.pop();
    // So does a plugin jar a file or seed puts in place; a plugin's own data does not.
    for (role, dest, offline) in [
        (ArtifactRole::File, "plugins/LuckPerms.jar", false),
        (ArtifactRole::Seed, "plugins/Seeded.jar", false),
        (ArtifactRole::File, "plugins/LuckPerms/config.yml", true),
        (ArtifactRole::File, "plugins/LuckPerms/libs/h2.jar", true),
        (ArtifactRole::File, "config/plugins/x.jar", true),
    ] {
        purpur.artifacts.push(Artifact {
            role,
            dest: dest.into(),
            sha256: sha(3),
        });
        assert_eq!(purpur.bake_offline(), offline, "{dest}");
        purpur.artifacts.pop();
    }
    let mut velocity = variant(
        "[server]\ntype = \"velocity\"\njar = \"v.jar\"\n",
        &bare(ServerType::Velocity, "", None),
    )
    .unwrap();
    assert!(velocity.bake_offline());
    velocity.artifacts.push(plugin);
    assert!(!velocity.bake_offline());
    // An unknown (newer) type never claims an offline bake.
    purpur.server.kind = ServerType::Other("forge".into());
    assert!(!purpur.bake_offline());
}

#[test]
fn a_resolution_for_another_server_is_an_internal_error() {
    let folia = "[server]\ntype = \"folia@26.3\"\neula = true\n";
    for (res, needle) in [
        (
            bare(ServerType::Paper, "26.3", Some(1)),
            "resolution is for paper@26.3, the recipe for folia@26.3",
        ),
        (
            bare(ServerType::Folia, "26.4", Some(1)),
            "resolution is for folia@26.4, the recipe for folia@26.3",
        ),
    ] {
        let e = variant(folia, &res).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::Internal);
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    }
    // A custom jar's resolution has no version.
    let e = variant(
        "[server]\ntype = \"paper\"\njar = \"p.jar\"\neula = true\n",
        &bare(ServerType::Paper, "26.3", None),
    )
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("resolution is for paper@26.3, the recipe for paper"),
        "{e}"
    );
}

#[test]
fn a_pinned_loader_must_match() {
    let text = "[server]\ntype = \"fabric@26.3+0.20.1\"\neula = true\n";
    let mut res = bare(ServerType::Fabric, "26.3", None);
    let e = variant(text, &res).unwrap_err();
    assert!(
        e.to_string()
            .contains("server.type: recipe pins loader 0.20.1, resolution found None"),
        "{e}"
    );
    res.server.loader = Some("0.20.0".into());
    let e = variant(text, &res).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
    assert!(
        e.to_string()
            .contains("recipe pins loader 0.20.1, resolution found Some(\"0.20.0\")"),
        "{e}"
    );
    // The latest loader takes whichever resolution found; it is in the resolved server.
    let r = variant("[server]\ntype = \"fabric@26.3\"\neula = true\n", &res).unwrap();
    assert_eq!(r.server.loader.as_deref(), Some("0.20.0"));
}

#[test]
fn maven_paths_take_plain_coordinates_only() {
    assert_eq!(
        maven_path("net.fabricmc:fabric-loader:0.20.1").as_deref(),
        Some("net/fabricmc/fabric-loader/0.20.1/fabric-loader-0.20.1.jar")
    );
    assert_eq!(
        maven_path("org.lwjgl:lwjgl:3.3.3:natives-linux").as_deref(),
        Some("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar")
    );
    assert_eq!(
        maven_path("a:b+c:1_2-3").as_deref(),
        Some("a/b+c/1_2-3/b+c-1_2-3.jar")
    );
    for bad in [
        "",
        "a:b",
        "a:b:c:d:e",
        "a::c",
        "a:b:..",
        "a:.:c",
        "a/b:c:d",
        "a:b:c d",
        "a:b:c:",
        "a:b:1\\2",
    ] {
        assert_eq!(maven_path(bad), None, "{bad:?}");
    }
    let lib = Library {
        name: "org.ow2.asm:asm:9.9".into(),
        sha256: sha(1),
    };
    assert_eq!(
        lib.maven_path().as_deref(),
        Some("org/ow2/asm/asm/9.9/asm-9.9.jar")
    );
}

#[test]
fn a_fabric_server_json_carries_its_launcher_vanilla_and_libraries() {
    let mut res = bare(ServerType::Fabric, "26.3", None);
    res.server.loader = Some("0.20.1".into());
    res.server.installer = Some("1.1.2".into());
    res.server.vanilla = Some(sha(20));
    res.server.libraries = vec![Library {
        name: "net.fabricmc:fabric-loader:0.20.1".into(),
        sha256: sha(21),
    }];
    let r = variant("[server]\ntype = \"fabric@26.3\"\neula = true\n", &res).unwrap();
    let json = serde_json::to_value(&r.server).unwrap();
    assert_eq!(json["loader"], "0.20.1");
    assert_eq!(json["installer"], "1.1.2");
    assert!(json.get("build").is_none(), "{json}");
    assert_eq!(json["libraries"][0]["name"], "net.fabricmc:fabric-loader:0.20.1");
    // Every pinned piece of the launcher's install is identity.
    let base = r.recipe_hash();
    let mut other = res.clone();
    other.server.libraries[0].sha256 = sha(22);
    assert_ne!(
        variant("[server]\ntype = \"fabric@26.3\"\neula = true\n", &other)
            .unwrap()
            .recipe_hash(),
        base
    );
    let mut other = res.clone();
    other.server.vanilla = Some(sha(23));
    assert_ne!(
        variant("[server]\ntype = \"fabric@26.3\"\neula = true\n", &other)
            .unwrap()
            .recipe_hash(),
        base
    );
    // A custom jar has no version in its JSON.
    let custom = variant(
        "[server]\ntype = \"vanilla\"\njar = \"v.jar\"\neula = true\n",
        &bare(ServerType::Vanilla, "", None),
    )
    .unwrap();
    let json = serde_json::to_value(&custom.server).unwrap();
    assert!(
        json.get("version").is_none() && json.get("loader").is_none(),
        "{json}"
    );
}
