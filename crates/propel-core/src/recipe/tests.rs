use super::*;
#[cfg(unix)]
use crate::digest::Sha256Hex;

const H: &str = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364";

/// Spec §5.3 example, verbatim except the `"…"` placeholder digest.
pub(crate) fn spec_example() -> String {
    format!(
        r#"schema = 1
name   = "lp-demo"                          # default snapshot name

[server]
type    = "paper@26.3#273"                  # v0.1: paper only; "paper@26.3" = the newest stable build (propel.lock records it)
sha256  = "{H}"   # optional; enforced if present
eula    = true                              # REQUIRED: explicit Mojang EULA acceptance; never implied

[server.properties]                         # merged over Propel defaults: online-mode=false, white-list=false
"online-mode" = false                       # (Paper 26.3 ships white-list=true [H]), enable-rcon=false
"view-distance" = 6

[[plugins]]
source  = "modrinth"                        # modrinth | url | path   (hangar → v0.2)
project = "luckperms"
version = "5.5.71"                          # exact version number; resolved to file url + sha512 via Modrinth v2
[[plugins]]
source = "url"
url    = "https://example.org/Foo-1.2.jar"
sha256 = "{H}"                                # required for url sources
[[plugins]]
source = "path"
path   = "build/libs/my-plugin.jar"         # single .jar OR a plugins/ directory (all *.jar); uploaded as blobs

[[files]]                                   # copied into the server dir BEFORE bake (plugins keep them)
src  = "test/LuckPerms/config.yml"
dest = "plugins/LuckPerms/config.yml"

[world]                                     # optional
path = "fixtures/world"                     # dir → deterministic tar blob → extracted as <level-name>/

[vm]
memory_mib = 2048
vcpus      = 2
run_mib    = 768                            # guest /run tmpfs cap (overlay upper + logs)
tmp_mib    = 256

[java]
heap = "1G"                                 # default memory_mib/2 → -Xms=-Xmx
args = []                                   # validated (§4.2)

[network]
ports  = [8123]                             # extra guest ports exposed (≤ 19)
egress = "none"                             # none | nat
dns    = ["1.1.1.1"]                        # used only when egress = "nat"

[snapshot]
ready    = "slp"                            # "slp" | "log:<regex>"; both also require Paper's "Done (" line
warmup   = [ {{ line = "lp creategroup base", expect = "successfully created", timeout = "10s" }} ]
settle   = "3s"                             # default; "500ms" for Paper and Purpur with warmup_join
warmup_join = true                          # default unless online-mode or white-list: one offline join, then its files are removed
prep     = true                             # GC.run + drop_caches before pause (needs init_on_free=1)
max_age  = "7d"
debug_exec = true
"#
    )
}

pub(crate) fn minimal() -> &'static str {
    "schema = 1\n[server]\ntype = \"paper@26.3\"\neula = true\n"
}

#[test]
fn parses_the_spec_example() {
    let r = Recipe::from_toml(&spec_example(), Some("propel.toml")).unwrap();
    r.validate_for_build(None).unwrap();
    assert_eq!(r.name.as_deref(), Some("lp-demo"));
    assert_eq!(r.server.build(), Some(&Build::Number(273)));
    assert_eq!(
        (r.server.kind.as_str(), r.server.version().unwrap()),
        ("paper", "26.3")
    );
    assert_eq!(r.server.type_spec(), "paper@26.3#273");
    assert_eq!(r.snapshot.warmup_join, Some(true));
    assert!(r.warmup_join());
    assert_eq!(r.server.sha256, Some(H.parse().unwrap()));
    assert_eq!(r.server.properties["view-distance"], PropertyValue::Int(6));
    assert_eq!(r.server.properties["online-mode"], PropertyValue::Bool(false));
    assert_eq!(
        r.plugins,
        vec![
            Plugin::Modrinth {
                project: "luckperms".into(),
                version: "5.5.71".into()
            },
            Plugin::Url {
                url: "https://example.org/Foo-1.2.jar".into(),
                sha256: H.parse().unwrap()
            },
            Plugin::Path {
                path: "build/libs/my-plugin.jar".into()
            },
        ]
    );
    assert_eq!(
        r.world,
        Some(World {
            path: "fixtures/world".into()
        })
    );
    assert_eq!(r.java.heap, Some(MemSize { mib: 1024 }));
    assert_eq!(r.network.ports, vec![8123]);
    assert_eq!(
        r.snapshot.warmup[0].expect.as_deref(),
        Some("successfully created")
    );
    assert_eq!(r.settle().as_millis(), 3_000);
    assert_eq!(r.snapshot.max_age.as_secs(), 604_800);
}

#[test]
fn defaults_apply_to_a_minimal_recipe() {
    let r = Recipe::from_toml(minimal(), None).unwrap();
    r.validate_for_build(None).unwrap();
    assert_eq!(
        r.vm,
        Vm {
            memory_mib: 2048,
            vcpus: 4,
            run_mib: 768,
            tmp_mib: 256
        }
    );
    assert_eq!(r.heap_mib(), 1024);
    assert_eq!(r.network, Network::default());
    assert_eq!(r.network.egress, Egress::None);
    assert_eq!(r.snapshot, SnapshotSpec::default());
    assert_eq!(r.snapshot.ready, ReadyCondition::Slp);
    assert!(r.snapshot.prep && r.snapshot.debug_exec && r.snapshot.bake.is_none());
    assert_eq!(r.settle().as_millis(), 500);
    assert_eq!(r.snapshot.warmup_join, None);
    assert!(r.warmup_join() && !r.online_mode());
}

#[test]
fn round_trips_through_toml() {
    for text in [spec_example(), minimal().to_owned()] {
        let r = Recipe::from_toml(&text, None).unwrap();
        let again = Recipe::from_toml(&r.to_toml(), None).unwrap();
        assert_eq!(again, r);
        // Serialising is a fixed point.
        assert_eq!(again.to_toml(), r.to_toml());
    }
}

#[test]
fn round_trips_through_json_for_the_api() {
    let r = Recipe::from_toml(&spec_example(), None).unwrap();
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["server"]["type"], serde_json::json!("paper@26.3#273"));
    assert_eq!(json["snapshot"]["max_age"], serde_json::json!("7d"));
    // A runtime up to 0.2.0 refuses the key, so it is only sent where it is set.
    assert!(json["files"][0].get("if_missing").is_none());
    assert_eq!(serde_json::from_value::<Recipe>(json).unwrap(), r);
}

#[test]
fn if_missing_round_trips() {
    let text = merge(
        minimal(),
        "[[files]]\nsrc = \"a\"\ndest = \"b\"\nif_missing = true\n",
    );
    let r = Recipe::from_toml(&text, None).unwrap();
    assert!(r.files[0].if_missing);
    assert_eq!(Recipe::from_toml(&r.to_toml(), None).unwrap(), r);
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["files"][0]["if_missing"], serde_json::json!(true));
    assert_eq!(serde_json::from_value::<Recipe>(json).unwrap(), r);
}

#[test]
fn unknown_keys_are_rejected_everywhere() {
    let cases = [
        ("bogus = 1\n", "top level"),
        ("[server]\nbogus = 1\n", "server"),
        ("[vm]\nmemory = 1\n", "vm"),
        ("[java]\nheap_size = \"1G\"\n", "java"),
        ("[network]\nport = [1]\n", "network"),
        ("[snapshot]\nsettel = \"1s\"\n", "snapshot"),
        (
            "[[plugins]]\nsource = \"path\"\npath = \"a.jar\"\nsha256 = \"x\"\n",
            "plugin",
        ),
        ("[[files]]\nsrc = \"a\"\ndest = \"b\"\nmode = 1\n", "files"),
        ("[world]\npath = \"w\"\nseed = 1\n", "world"),
        ("[[snapshot.warmup]]\nline = \"x\"\nwait = \"1s\"\n", "warmup"),
    ];
    for (extra, what) in cases {
        let text = merge(minimal(), extra);
        let e = Recipe::from_toml(&text, Some("p.toml")).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid, "{what}");
        assert!(e.to_string().contains("p.toml"), "{what}: {e}");
    }
}

/// A `[dev]` table with keys that no recipe has, one of them in a table of its own.
pub(crate) const DEV: &str = "[dev]\nbuild = \"make jar\"\n[dev.watch]\npaths = [\"src\"]\n";

#[test]
fn the_dev_table_is_ignored_and_nothing_else() {
    for text in [spec_example(), minimal().to_owned()] {
        let r = Recipe::from_toml(&text, None).unwrap();
        // As a table and as dotted keys.
        for with in [merge(&text, DEV), format!("dev.build = \"x\"\n{text}")] {
            assert_eq!(Recipe::from_toml(&with, None).unwrap(), r, "{with}");
        }
    }
    // One that isn't a table is a mistake, and the error says where.
    for (bad, byte) in [("dev = true\n", 6), ("dev = [{ build = \"x\" }]\n", 6)] {
        let e = Recipe::from_toml(&format!("{bad}{}", minimal()), Some("p.toml")).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
        assert_eq!(
            e.to_string(),
            format!("invalid recipe p.toml: dev: must be a table, `[dev]` (at byte {byte})")
        );
    }
    // Next to it every other unknown key is still an error, with its place; so is a `dev` elsewhere.
    for (extra, key) in [
        ("[devel]\nbuild = 1\n", "devel"),
        ("[vm]\ndev = 1\n", "dev"),
        ("[vm.dev]\nbuild = 1\n", "dev"),
    ] {
        let text = merge(&merge(minimal(), DEV), extra);
        let e = Recipe::from_toml(&text, None).unwrap_err().to_string();
        assert!(e.contains(&format!("unknown field `{key}`")), "{e}");
        let at = text.rfind(key).unwrap();
        assert!(e.ends_with(&format!("(at byte {at})")), "{at}: {e}");
    }
}

/// Appends `extra` tables to a recipe; a `[server]` fragment is spliced into the existing table.
fn merge(base: &str, extra: &str) -> String {
    match extra.strip_prefix("[server]\n") {
        Some(rest) => base.replacen("[server]\n", &format!("[server]\n{rest}"), 1),
        None if extra.contains('[') => format!("{base}{extra}"),
        None => format!("{extra}{base}"),
    }
}

#[test]
fn rejects_wrong_types_and_values_at_parse_time() {
    for (from, to) in [
        ("\"paper@26.3\"", "\"paper@26.3#latest\""),
        ("\"paper@26.3\"", "\"paper@26.3#-1\""),
        ("\"paper@26.3\"", "\"paper@26.3#4294967296\""),
        ("\"paper@26.3\"", "\"paper@26.3#1.5\""),
        ("\"paper@26.3\"", "[\"paper@26.3\"]"),
        ("eula = true", "eula = \"yes\""),
        ("eula = true\n", ""),
    ] {
        let text = minimal().replace(from, to);
        assert!(Recipe::from_toml(&text, None).is_err(), "{to}");
    }
    for extra in [
        "[java]\nheap = \"1T\"\n",
        "[java]\nheap = \"0G\"\n",
        "[java]\nheap = \"G\"\n",
        "[java]\nheap = \"99999999G\"\n",
        "[snapshot]\nready = \"tcp\"\n",
        "[snapshot]\nready = \"log:\"\n",
        "[snapshot]\nsettle = \"soon\"\n",
        "[[plugins]]\nsource = \"hangar\"\nproject = \"x\"\n",
        "[[plugins]]\nsource = \"url\"\nurl = \"https://x/y.jar\"\n",
        "[[plugins]]\nsource = \"url\"\nurl = \"https://x/y.jar\"\nsha256 = \"…\"\n",
        "[server.properties]\nratio = 1.5\n",
    ] {
        assert!(
            Recipe::from_toml(&merge(minimal(), extra), None).is_err(),
            "{extra}"
        );
    }
}

/// Server types and egress modes are open vocabularies (a v0.2 manifest may carry new ones), so
/// an unknown value parses and is then refused by validation, by name.
#[test]
fn unknown_vocabulary_parses_but_fails_validation() {
    for (text, want) in [
        (
            minimal().replace("type = \"paper@26.3\"", "type = \"forge@1.21\""),
            "server.type: unknown",
        ),
        (
            merge(minimal(), "[network]\negress = \"bridge\"\n"),
            "network.egress: unknown",
        ),
    ] {
        let r = Recipe::from_toml(&text, None).unwrap();
        let e = r.validate(None).unwrap_err();
        assert!(e.to_string().contains(want), "want {want:?} in {e}");
    }
}

#[test]
fn validation_reports_every_problem() {
    let base = minimal()
        .replace("schema = 1", "schema = 2")
        .replace("eula = true", "eula = false");
    let text = merge(
        &format!("name = \"Bad Name\"\n{base}"),
        r#"[[plugins]]
source = "modrinth"
project = ""
version = "1"
[[plugins]]
source = "url"
url = "ftp://x/y.jar"
sha256 = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364"
[[plugins]]
source = "path"
path = " "
[[files]]
src = ""
dest = "../escape"
[[files]]
src = "a"
dest = "same"
[[files]]
src = "b"
dest = "same"
[world]
path = ""
[vm]
memory_mib = 511
vcpus = 0
run_mib = 1
tmp_mib = 1
[java]
heap = "1G"
args = ["-XX:+UseZGC", "-XX:+AlwaysPreTouch", "-XX:G1PeriodicGCInterval=1000", "-Xmx2G", "-javaagent:/x/propel-guard-agent.jar", "-javaagent:/x/propel-renew-agent.jar", "-Djava.security.properties=/x", "-XX:+UseParallelGC", "-Dok=1"]
[network]
ports = [25565, 0, 8123, 8123]
dns = ["dns.google", "169.254.169.254"]
[snapshot]
ready = "log:("
settle = "0s"
max_age = "30s"
[[snapshot.warmup]]
line = ""
expect = "("
timeout = "0s"
"#,
    );
    let r = Recipe::from_toml(&text, None).unwrap();
    let Err(PropelError::RecipeInvalid { problems, .. }) = r.validate_for_build(Some("x")) else {
        panic!()
    };
    let expect = [
        "server.eula: must be true",
        "schema: must be 1, got 2",
        "name: \"Bad Name\" must match",
        "plugins[0]: modrinth needs project",
        "plugins[1].url: must be http(s)",
        "plugins[2].path: must not be empty",
        "files[0].src: must not be empty",
        "files[0].dest: must be a relative path",
        "files[2].dest: duplicate \"same\"",
        "world.path: must not be empty",
        "vm.memory_mib",
        "vm.vcpus",
        "vm.run_mib",
        "vm.tmp_mib",
        "java.heap: 1024 must be smaller than vm.memory_mib (511 MiB)",
        "java.args[0] \"-XX:+UseZGC\"",
        "java.args[1] \"-XX:+AlwaysPreTouch\"",
        "java.args[2] \"-XX:G1PeriodicGCInterval=1000\"",
        "java.args[3] \"-Xmx2G\"",
        "java.args[4] \"-javaagent:/x/propel-guard-agent.jar\"",
        "java.args[5] \"-javaagent:/x/propel-renew-agent.jar\"",
        "java.args[6]",
        "java.args[7] \"-XX:+UseParallelGC\"",
        "network.ports: 25565 is not allowed",
        "network.ports: 0 is not allowed",
        "network.ports: duplicate 8123",
        "network.dns: \"dns.google\" is not an IP address",
        "network.dns: \"169.254.169.254\" is a private, link-local or loopback address",
        "snapshot.ready: invalid regex",
        "snapshot.warmup[0].line",
        "snapshot.warmup[0].expect: invalid regex",
        "snapshot.warmup[0].timeout: must be > 0",
        "snapshot.max_age: must be ≥ 1m",
    ];
    for e in expect {
        assert!(
            problems.iter().any(|p| p.starts_with(e)),
            "missing {e:?} in {problems:#?}"
        );
    }
    assert_eq!(problems.len(), expect.len(), "{problems:#?}");
}

#[test]
fn port_and_heap_limits() {
    let ports: Vec<String> = (1..=20).map(|p| (8000 + p).to_string()).collect();
    let text = merge(minimal(), &format!("[network]\nports = [{}]\n", ports.join(",")));
    let e = Recipe::from_toml(&text, None)
        .unwrap()
        .validate(None)
        .unwrap_err();
    assert!(e.to_string().contains("at most 19 extra ports"));
    let ok = merge(
        minimal(),
        &format!("[network]\nports = [{}]\n", ports[..19].join(",")),
    );
    Recipe::from_toml(&ok, None).unwrap().validate(None).unwrap();
    let heap = merge(minimal(), "[java]\nheap = \"1536M\"\n");
    let r = Recipe::from_toml(&heap, None).unwrap();
    assert_eq!(r.heap_mib(), 1536);
    for (memory, paper, velocity) in [
        (1024, 480, 512),
        (1280, 600, 640),
        (1536, 768, 768),
        (4096, 2048, 2048),
    ] {
        assert_eq!(default_heap_mib(GuestServer::Paper, memory), paper);
        assert_eq!(default_heap_mib(GuestServer::Velocity, memory), velocity);
    }
    assert_eq!(r.java.heap.unwrap().to_string(), "1536M");
    assert_eq!("2g".parse::<MemSize>().unwrap().to_string(), "2G");
    assert_eq!("512m".parse::<MemSize>().unwrap().mib, 512);
    assert!("1024".parse::<MemSize>().is_err());
    assert!("".parse::<MemSize>().is_err());
}

#[test]
fn a_java_arg_that_is_not_an_option_is_refused() {
    // `java <args> -jar paper.jar` would read any of these as the main class.
    for a in ["", " ", "nogui", " -Dx=1", "\t-Xss1M"] {
        let why = crate::recipe::java_arg_problem(a).unwrap_or_else(|| panic!("{a:?} passed"));
        assert!(why.starts_with("not a JVM option"), "{a:?}: {why}");
    }
    let text = merge(minimal(), "[java]\nargs = [\"-Dok=1\", \"\"]\n");
    let e = Recipe::from_toml(&text, None)
        .unwrap()
        .validate(None)
        .unwrap_err();
    assert!(
        e.to_string().contains("java.args[1] \"\": not a JVM option"),
        "{e}"
    );
    // Options pass, and trailing whitespace still meets the rules (trimmed).
    for a in ["-Dok=1", "-XX:+UseG1GC", "-Xss1M"] {
        assert_eq!(crate::recipe::java_arg_problem(a), None, "{a}");
    }
    assert!(crate::recipe::java_arg_problem("-Xmx2G ").is_some());
    assert!(crate::boot::check_java_args(&["x".into()]).is_err());
}

#[test]
fn ready_log_condition_and_properties_display() {
    let text = merge(minimal(), "[snapshot]\nready = \"log:Done \\\\(\"\n");
    let r = Recipe::from_toml(&text, None).unwrap();
    assert_eq!(r.snapshot.ready, ReadyCondition::Log("Done \\(".into()));
    assert_eq!(r.snapshot.ready.to_string(), "log:Done \\(");
    r.validate(None).unwrap();
    assert_eq!(PropertyValue::Bool(true).to_string(), "true");
    assert_eq!(PropertyValue::Int(-3).to_string(), "-3");
    assert_eq!(PropertyValue::String("x y".into()).to_string(), "x y");
}

#[test]
fn eula_false_alone_is_reported_alone() {
    let r = Recipe::from_toml(&minimal().replace("eula = true", "eula = false"), None).unwrap();
    r.validate(None).unwrap();
    let Err(PropelError::RecipeInvalid { problems, path }) = r.validate_for_build(Some("propel.toml")) else {
        panic!()
    };
    assert_eq!(problems.len(), 1);
    assert_eq!(path.as_deref(), Some("propel.toml"));
}

#[test]
fn server_type_strings_parse_strictly() {
    let ok = |s: &str| parse_server_type(s).unwrap();
    assert_eq!(
        ok("paper@26.3"),
        (ServerType::Paper, "26.3".into(), Build::LatestStable)
    );
    assert_eq!(
        ok("paper@26.3#273"),
        (ServerType::Paper, "26.3".into(), Build::Number(273))
    );
    assert_eq!(ok("paper@1.21.11-rc3#7").1, "1.21.11-rc3");
    // Another software parses (validation names it); so does an odd version.
    assert_eq!(ok("forge@1.21").0, ServerType::Other("forge".into()));
    assert_eq!(ok("folia@26.3").0, ServerType::Folia);
    assert_eq!(ok("fabric@26.3+0.20.1").2, Build::Loader("0.20.1".into()));
    assert_eq!(ok("paper@26@3").1, "26@3");
    for (s, needle) in [
        ("paper", "\"paper\" needs a version: type = \"paper@<version>\""),
        (
            "vanilla",
            "\"vanilla\" needs a custom jar: jar = \"<path>\" or url + sha256",
        ),
        ("26.3", "expected <software>@<version>[#<build>]"),
        ("", "expected <software>@<version>[#<build>]"),
        ("@26.3", "the server software is missing"),
        ("paper@", "the version is missing"),
        ("paper@#273", "the version is missing"),
        ("paper@26.3#", "must be a number ≥ 1"),
        ("paper@26.3#0", "must be a number ≥ 1"),
        ("paper@26.3#+273", "must be a number ≥ 1"),
        ("paper@26.3#x", "must be a number ≥ 1"),
        ("paper@26.3#99999999999", "must be a number ≥ 1"),
    ] {
        let e = parse_server_type(s).unwrap_err();
        assert!(e.contains(needle), "{s:?}: {e}");
    }
    // A type string survives the round trip through TOML and JSON.
    for spec in ["paper@26.3", "paper@26.3#273"] {
        let r = Recipe::from_toml(&format!("[server]\ntype = \"{spec}\"\neula = true\n"), None).unwrap();
        assert_eq!(r.server.type_spec(), spec);
        assert!(
            r.to_toml().contains(&format!("type = \"{spec}\"")),
            "{}",
            r.to_toml()
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["server"]["type"], spec);
        assert_eq!(serde_json::from_value::<Recipe>(json).unwrap(), r);
    }
}

#[test]
fn the_pre_v0_1_server_keys_are_refused_with_their_replacement() {
    for (server, fix) in [
        ("paper = \"26.3\"", "type = \"paper@26.3\""),
        ("paper = \"26.3#273\"", "type = \"paper@26.3#273\""),
        (
            "paper = 26",
            "type = \"paper@<version>\" (or \"paper@<version>#<build>\")",
        ),
        (
            "type = \"paper\"\nversion = \"26.3\"\nbuild = 273",
            "type = \"paper@26.3#273\"",
        ),
        (
            "type = \"paper\"\nversion = \"26.3\"\nbuild = \"latest-stable\"",
            "type = \"paper@26.3\"",
        ),
        ("version = \"26.3\"", "type = \"paper@26.3\""),
        (
            "type = \"paper@26.3\"\nversion = \"26.4\"",
            "type = \"paper@26.4\"",
        ),
        ("type = \"paper@26.3\"\nbuild = 7", "type = \"paper@<version>\""),
    ] {
        let text = format!("[server]\n{server}\neula = true\n");
        let e = Recipe::from_toml(&text, Some("propel.toml")).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
        let s = e.to_string();
        assert!(
            s.contains("no longer supported; the server is one string now"),
            "{text}: {s}"
        );
        assert!(s.contains(fix), "{text}: want {fix}: {s}");
    }
    // Every legacy key is named.
    let e = Recipe::from_toml(
        "[server]\npaper = \"26.3\"\nversion = \"1\"\nbuild = 2\neula = true\n",
        None,
    )
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("server.paper, server.version, server.build: no longer supported"),
        "{e}"
    );
}

#[test]
fn an_unknown_software_or_a_bad_version_is_a_validation_problem() {
    let r = Recipe::from_toml("[server]\ntype = \"forge@1.21\"\neula = true\n", None).unwrap();
    let e = r.validate(None).unwrap_err().to_string();
    assert!(
        e.contains(
            "server.type: unknown server software \"forge\" (supported: paper, folia, purpur, \
             fabric, velocity, vanilla)"
        ),
        "{e}"
    );
    let r = Recipe::from_toml("[server]\ntype = \"paper@26/3\"\neula = true\n", None).unwrap();
    let e = r.validate(None).unwrap_err().to_string();
    assert!(
        e.contains("server.type: \"26/3\" is not a Paper version (e.g. \"paper@26.3\")"),
        "{e}"
    );
    let e = Recipe::from_toml("[server]\ntype = 26\neula = true\n", None).unwrap_err();
    assert!(e.to_string().contains("expected a string"), "{e}");
}

#[test]
fn warmup_join_defaults_from_online_mode_and_the_white_list() {
    let r = |props: &str, snap: &str| {
        Recipe::from_toml(
            &format!("[server]\ntype = \"paper@26.3\"\neula = true\n[server.properties]\n{props}\n[snapshot]\n{snap}\n"),
            None,
        )
        .unwrap()
    };
    for (props, snap, want) in [
        ("", "", true),
        ("\"online-mode\" = false", "", true),
        ("\"online-mode\" = true", "", false),
        ("\"online-mode\" = \"TRUE\"", "", false),
        ("\"online-mode\" = \"no\"", "", true),
        // Java's Properties drops the whitespace after `=`, but keeps what trails the value.
        ("\"online-mode\" = \" \\ttrue\"", "", false),
        ("\"online-mode\" = \"true \"", "", true),
        ("\"online-mode\" = 1", "", true),
        ("\"white-list\" = true", "", false),
        ("\"white-list\" = true", "warmup_join = true", true),
        ("", "warmup_join = false", false),
    ] {
        let rec = r(props, snap);
        assert_eq!(rec.warmup_join(), want, "{props} / {snap}");
        rec.validate_for_build(None).unwrap();
    }
    // The build does less for these before the snapshot, so they get longer for it by themselves.
    for (props, snap, want) in [
        ("", "", 500),
        ("", "warmup_join = false", 3_000),
        ("\"online-mode\" = true", "", 3_000),
        ("\"online-mode\" = true", "settle = \"1s\"", 1_000),
        ("", "settle = \"0s\"", 0),
    ] {
        assert_eq!(r(props, snap).settle().as_millis(), want, "{props} / {snap}");
    }
    for (kind, want) in [
        ("purpur@26.3", 500),
        ("folia@26.3", 3_000),
        ("fabric@26.3", 3_000),
    ] {
        let r = Recipe::from_toml(&format!("[server]\ntype = \"{kind}\"\neula = true\n"), None).unwrap();
        assert_eq!(r.settle().as_millis(), want, "{kind}");
    }
    let e = r("\"online-mode\" = true", "warmup_join = true")
        .validate_for_build(None)
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("snapshot.warmup_join: the warmup join is an offline login"),
        "{e}"
    );
    // Off explicitly with online mode is fine.
    r("\"online-mode\" = true", "warmup_join = false")
        .validate_for_build(None)
        .unwrap();
    assert!(property_on(&BTreeMap::new(), "x", true));
}

#[test]
fn names() {
    for ok in ["a", "lp-demo", "0", "a.b_c-d", &"a".repeat(63)] {
        validate_name(ok).unwrap();
    }
    for bad in ["", "-a", ".a", "_a", "A", "a b", "a/b", "ü", &"a".repeat(64)] {
        assert!(validate_name(bad).is_err(), "{bad}");
    }
}

#[cfg(unix)]
#[test]
fn path_plugins_accept_a_jar_or_a_directory_of_jars() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    std::fs::create_dir_all(base.join("build/libs/nested")).unwrap();
    std::fs::write(base.join("build/libs/b-plugin.jar"), b"b").unwrap();
    std::fs::write(base.join("build/libs/a-plugin.JAR"), b"a").unwrap();
    std::fs::write(base.join("build/libs/readme.txt"), b"x").unwrap();
    std::fs::write(base.join("build/libs/nested/c.jar"), b"c").unwrap();
    std::fs::create_dir(base.join("build/libs/dir.jar")).unwrap();
    std::fs::create_dir(base.join("empty")).unwrap();
    // Links out of the recipe directory: a jar, and a jar inside a linked-to directory.
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("x.jar"), b"x").unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("x.jar"), base.join("link")).unwrap();
    std::fs::create_dir(base.join("libs-link")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("x.jar"), base.join("libs-link/x.jar")).unwrap();

    let one = expand_path_plugin(base, "build/libs/b-plugin.jar", None).unwrap();
    assert_eq!(one, vec![base.join("build/libs/b-plugin.jar")]);

    let all = expand_path_plugin(base, "build/libs", None).unwrap();
    assert_eq!(
        all,
        vec![
            base.join("build/libs/a-plugin.JAR"),
            base.join("build/libs/b-plugin.jar")
        ]
    );

    for (p, needle) in [
        ("build/libs/readme.txt", "not a .jar file"),
        ("empty", "contains no .jar files"),
        ("missing", "plugins path: \"missing\": No such file"),
        ("../outside", "inside the recipe directory"),
        ("/etc", "inside the recipe directory"),
        ("link", "through a symlink"),
        ("libs-link", "through a symlink"),
    ] {
        let e = expand_path_plugin(base, p, Some("x/propel.toml")).unwrap_err();
        assert!(e.to_string().starts_with("invalid recipe x/propel.toml: "), "{e}");
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
        assert!(e.to_string().contains(needle), "{p}: {e}");
    }
    let _ = Sha256Hex::of(b"");
}

#[test]
fn warmup_timeout_defaults_to_ten_seconds() {
    let text = merge(minimal(), "[[snapshot.warmup]]\nline = \"list\"\n");
    let r = Recipe::from_toml(&text, None).unwrap();
    assert_eq!(r.snapshot.warmup[0].timeout.as_millis(), 10_000);
    assert_eq!(r.snapshot.warmup[0].expect, None);
}

#[test]
fn the_server_port_is_propels() {
    let text = merge(minimal(), "[server.properties]\nserver-port = 25566\n");
    let r = Recipe::from_toml(&text, None).unwrap();
    let e = r.validate(None).unwrap_err().to_string();
    assert!(
        e.contains("server.properties.server-port: the game port is always 25565"),
        "{e}"
    );
}

#[test]
fn port_problems_are_shared_with_ad_hoc_boots() {
    assert!(port_problems(&[8123, 8124]).is_empty());
    assert_eq!(
        port_problems(&[0, 25565, 7, 7]),
        [
            "0 is not allowed (the game port is always exposed)",
            "25565 is not allowed (the game port is always exposed)",
            "duplicate 7",
        ]
    );
    let many: Vec<u16> = (1..=20).collect();
    assert_eq!(port_problems(&many), ["at most 19 extra ports"]);
}

#[test]
fn the_three_line_shorthand_is_the_minimal_recipe() {
    let short = "[server]\ntype = \"paper@26.3\"\neula  = true\n";
    let r = Recipe::from_toml(short, None).unwrap();
    assert_eq!(r, Recipe::from_toml(minimal(), None).unwrap());
    r.validate_for_build(None).unwrap();
    let pinned = Recipe::from_toml("[server]\ntype = \"paper@26.3#273\"\neula = true\n", None).unwrap();
    assert_eq!(pinned.server.build(), Some(&Build::Number(273)));
    assert_eq!(pinned.server.version(), Some("26.3"));
    assert_eq!(pinned.server.kind, ServerType::Paper);
    assert_eq!(pinned.schema, RECIPE_SCHEMA, "schema defaults to 1");
}

#[test]
fn plugin_strings_expand_to_full_entries_under_server_or_top_level() {
    let want = vec![
        Plugin::Path {
            path: "./plugins".into(),
        },
        Plugin::Modrinth {
            project: "luckperms".into(),
            version: "5.5.71".into(),
        },
        Plugin::Path {
            path: "build/libs/x.jar".into(),
        },
    ];
    let list = r#"["./plugins", "modrinth:luckperms@5.5.71", "build/libs/x.jar"]"#;
    let under_server = format!("[server]\ntype = \"paper@26.3\"\neula = true\nplugins = {list}\n");
    let top = format!("plugins = {list}\n[server]\ntype = \"paper@26.3\"\neula = true\n");
    for text in [under_server, top] {
        let r = Recipe::from_toml(&text, None).unwrap();
        assert_eq!(r.plugins, want, "{text}");
    }
    // Strings and tables mix in one top-level array, and the full spelling is untouched.
    let mixed = Recipe::from_toml(
        &format!(
            "plugins = [\"a.jar\", {{ source = \"url\", url = \"https://e.org/f.jar\", sha256 = \"{H}\" }}]\n{}",
            minimal()
        ),
        None,
    )
    .unwrap();
    assert_eq!(mixed.plugins.len(), 2);
    assert!(matches!(mixed.plugins[1], Plugin::Url { .. }));
}

#[test]
fn plugin_shorthand_and_full_spelling_hash_identically() {
    use crate::resolved::{Resolution, ResolvedFile, ResolvedRecipe};
    let short =
        "[server]\ntype = \"paper@26.3#273\"\neula = true\nplugins = [\"modrinth:luckperms@5.5.71\"]\n";
    let full = "schema = 1\n[server]\ntype = \"paper@26.3#273\"\neula = true\n\
                [[plugins]]\nsource = \"modrinth\"\nproject = \"luckperms\"\nversion = \"5.5.71\"\n";
    let res = Resolution {
        plugins: vec![ResolvedFile {
            dest: "plugins/LuckPerms-Bukkit-5.5.71.jar".into(),
            sha256: H.parse().unwrap(),
        }],
        ..Resolution::paper(273, H.parse().unwrap())
    };
    let h = |t: &str| {
        ResolvedRecipe::new(&Recipe::from_toml(t, None).unwrap(), &res)
            .unwrap()
            .recipe_hash()
    };
    assert_eq!(h(short), h(full));
}

#[test]
fn a_missing_eula_is_refused_with_the_fix() {
    for text in [
        "[server]\ntype = \"paper@26.3\"\n",
        "schema = 1\n[server]\ntype = \"paper@26.3#1\"\n",
    ] {
        let e = Recipe::from_toml(text, Some("x/propel.toml")).unwrap_err();
        let s = e.to_string();
        assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
        assert!(
            s.contains("server.eula: missing") && s.contains("eula = true"),
            "{s}"
        );
        assert!(s.contains("x/propel.toml"), "{s}");
    }
    let e = Recipe::from_toml("[server]\ntype = \"paper@26.3\"\neula = false\n", None)
        .unwrap()
        .validate_for_build(None)
        .unwrap_err();
    assert!(e.to_string().contains(EULA_FALSE), "{e}");
}

#[test]
fn bad_shorthand_is_reported_all_at_once() {
    let e = Recipe::from_toml(
        "plugins = [\"x.jar\"]\n[server]\npaper = \"26.3#x\"\neula = true\nplugins = [\"modrinth:lp\", \"https://e.org/a.jar\", \"\"]\n",
        None,
    )
    .unwrap_err();
    let PropelError::RecipeInvalid { problems, .. } = &e else {
        panic!("{e:?}")
    };
    let all = problems.join("\n");
    for needle in [
        "server.paper: no longer supported",
        "given both under [server] and at the top level",
    ] {
        assert!(all.contains(needle), "{needle}: {all}");
    }
    let cases = [
        ("[server]\ntype = \"paper@26.3#0\"\neula = true\n", "≥ 1"),
        (
            "[server]\ntype = \"paper@#5\"\neula = true\n",
            "the version is missing",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = \"x\"\n",
            "plugins: must be a list",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = [\"modrinth:lp@\"]\n",
            "modrinth:<project>@<exact version>",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = [\"http://e.org/a.jar\"]\n",
            "needs its sha256",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = [\" \"]\n",
            "is empty",
        ),
        // A plugin-shorthand recipe still rejects unknown keys (after the rewrite, without spans).
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\ntypo = 1\nplugins = [\"a.jar\"]\n",
            "unknown field `typo`",
        ),
    ];
    for (text, needle) in cases {
        let e = Recipe::from_toml(text, None).unwrap_err();
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    }
}

#[test]
fn inputs_stay_inside_the_recipe_dir_and_off_propels_own_paths() {
    let base = "[server]\ntype = \"paper@26.3\"\neula = true\n";
    let cases = [
        (
            format!("plugins = [\"../x.jar\"]\n{base}"),
            "plugins[0].path: \"../x.jar\" must be a relative path inside the recipe directory",
        ),
        (
            format!("plugins = [\"/opt/x.jar\"]\n{base}"),
            "plugins[0].path: \"/opt/x.jar\"",
        ),
        (
            format!("{base}[[files]]\nsrc = \"/etc/shadow\"\ndest = \"x\"\n"),
            "files[0].src: \"/etc/shadow\"",
        ),
        (
            format!("{base}[[files]]\nsrc = \"a/../../b\"\ndest = \"x\"\n"),
            "files[0].src",
        ),
        (format!("{base}[world]\npath = \"..\"\n"), "world.path: \"..\""),
        (
            format!("{base}[[files]]\nsrc = \"a\"\ndest = \"eula.txt\"\n"),
            "files[0].dest: \"eula.txt\" is written by Propel",
        ),
        (
            format!("{base}[[files]]\nsrc = \"a\"\ndest = \".propel/launch.json\"\n"),
            "is written by Propel",
        ),
        (
            format!("{base}[[files]]\nsrc = \"a\"\ndest = \"./paper.jar\"\n"),
            "\"paper.jar\" is written by Propel",
        ),
        (
            format!("{base}[server.properties]\n\"level-name\" = \"plugins\"\n"),
            "level-name: \"plugins\" is one of the server's own",
        ),
        (
            format!("{base}[server.properties]\n\"level-name\" = \"bukkit.yml\"\n"),
            "level-name: \"bukkit.yml\" is one of the server's own",
        ),
        (
            format!("{base}[server.properties]\n\"level-name\" = \"a/b\"\n"),
            "must be one directory name",
        ),
        (format!("name = \"snp_x\"\n{base}"), "must not start with `snp_`"),
        (base.replace("26.3", "26.3?x"), "is not a Paper version"),
        (base.replace("paper@26.3", "paper@26.3#+273"), "must be a number"),
        (
            format!("plugins = [\"hangar:luckperms@5\"]\n{base}"),
            "unknown source \"hangar\"",
        ),
        (
            format!("{base}[snapshot]\nmax_age = \"59s\"\n"),
            "snapshot.max_age: must be ≥ 1m",
        ),
    ];
    for (text, needle) in cases {
        let e = Recipe::from_toml(&text, None)
            .and_then(|r| r.validate_for_build(None))
            .unwrap_err();
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    }
    // `C:`-style single letters are paths, not schemes; `.` and plain subpaths are fine.
    assert!(matches!(
        parse_plugin_shorthand("C:x.jar"),
        Ok(Plugin::Path { .. })
    ));
    for ok in [".", "plugins", "./a/b.jar"] {
        assert!(is_confined(ok), "{ok}");
    }
    assert!(!is_confined("") && !is_confined("a/../..") && !is_confined("/x"));
    if cfg!(windows) {
        // A Windows client reads local inputs with its own separators: a drive, a share, a
        // verbatim path or a `..` in either spelling never leaves the recipe directory.
        for bad in [
            "..\\x",
            "a\\..\\..\\x",
            "C:foo",
            "C:\\x",
            "\\x",
            "\\\\srv\\share\\x",
            "\\\\?\\C:\\x",
        ] {
            assert!(!is_confined(bad), "{bad:?}");
        }
        assert!(is_confined("plugins\\a.jar"));
    }
    assert!(
        written_by_propel(".propel") && written_by_propel("eula.txt") && !written_by_propel("eula.txt.bak")
    );
    assert!(is_plugin_jar_name("A.JAR") && !is_plugin_jar_name(".x.jar") && !is_plugin_jar_name("x.zip"));
    assert!(is_plain_jar_name("A.JAR"));
    for path in [
        "a/b.jar", "a\\b.jar", "a\0.jar", "../x.jar", ".x.jar", "x.zip", "",
    ] {
        assert!(!is_plain_jar_name(path), "{path:?}");
    }
    validate_snapshot_name("snp").unwrap();
    assert!(max_age_problem("x", HumanDuration::from_secs(60)).is_none());
    assert!(
        max_age_problem("x", HumanDuration::from_secs(1 << 53))
            .unwrap()
            .contains("too long")
    );
}

#[cfg(unix)]
#[test]
fn confine_follows_symlinks() {
    let d = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("w")).unwrap();
    std::os::unix::fs::symlink(outside.path(), d.path().join("out")).unwrap();
    let ok = confine(d.path(), "w", "world.path", None).unwrap();
    assert_eq!(ok, d.path().canonicalize().unwrap().join("w"));
    let e = confine(d.path(), "out", "world.path", Some("p/propel.toml")).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::RecipeInvalid);
    assert!(
        e.to_string()
            .contains("through a symlink, outside the recipe directory"),
        "{e}"
    );
    let e = confine(&d.path().join("nope"), "w", "world.path", None).unwrap_err();
    assert!(e.to_string().contains("the recipe directory"), "{e}");
}

/// The restore ITs' recipe (`tests/it/propel.toml`) stays valid.
#[test]
fn the_restore_it_recipe_is_valid() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/it/propel.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let r = Recipe::from_toml(&text, Some("tests/it/propel.toml")).unwrap();
    r.validate_for_build(Some("tests/it/propel.toml")).unwrap();
    assert_eq!(r.name.as_deref(), Some("it"));
    assert_eq!(r.network.egress, Egress::Nat);
    assert_eq!(r.network.ports, vec![8123]);
    assert_eq!(r.snapshot.warmup.len(), 2);
    assert_eq!(
        r.server.properties["level-seed"],
        PropertyValue::String("propel-it".into())
    );
}

// ---- server variants ---------------------------------------------------------------------------

/// Parses `text` (which must parse) and returns its validation problems, joined.
fn problems_of(text: &str) -> String {
    let r = Recipe::from_toml(text, None).unwrap_or_else(|e| panic!("{text}: {e}"));
    match r.validate(None) {
        Ok(()) => String::new(),
        Err(e) => e.to_string(),
    }
}

/// `text` is refused at parse time; the error.
fn parse_error(text: &str) -> String {
    Recipe::from_toml(text, None).unwrap_err().to_string()
}

#[test]
fn server_type_helpers_describe_each_software() {
    use propel_proto::guest::GuestServer as G;
    let all = [
        ServerType::Paper,
        ServerType::Folia,
        ServerType::Purpur,
        ServerType::Fabric,
        ServerType::Velocity,
        ServerType::Vanilla,
    ];
    let rows: Vec<_> = all
        .iter()
        .map(|k| {
            (
                k.paper_family(),
                k.is_proxy(),
                k.managed(),
                k.takes_plugins(),
                k.takes_mods(),
                k.guest(),
                k.title(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (true, false, true, true, false, G::Paper, "Paper".to_owned()),
            (true, false, true, true, false, G::Folia, "Folia".to_owned()),
            (true, false, true, true, false, G::Purpur, "Purpur".to_owned()),
            (false, false, true, false, true, G::Fabric, "Fabric".to_owned()),
            (false, true, true, true, false, G::Velocity, "Velocity".to_owned()),
            (
                false,
                false,
                false,
                false,
                false,
                G::Vanilla,
                "Vanilla".to_owned()
            ),
        ]
    );
    let other = ServerType::Other("forge".into());
    assert_eq!(other.guest(), G::Paper);
    assert_eq!(other.title(), "Forge");
    assert!(!other.managed() && !other.takes_plugins() && !other.takes_mods());
    assert_eq!(ServerType::Other(String::new()).title(), "");
    let holding: Vec<_> = all.iter().filter(|k| k.holds_chunks()).collect();
    assert_eq!(holding, [&ServerType::Paper, &ServerType::Purpur]);
    assert!(other.holds_chunks(), "taken for a Paper");
}

#[test]
fn managed_variants_parse_with_their_build_or_loader() {
    let fabric = Recipe::from_toml(
        "[server]\ntype = \"fabric@26.3+0.20.1\"\ninstaller = \"1.1.2\"\neula = true\n\
         mods = [\"modrinth:lithium@0.1\"]\n",
        None,
    )
    .unwrap();
    fabric.validate_for_build(None).unwrap();
    assert_eq!(fabric.server.kind, ServerType::Fabric);
    assert_eq!(fabric.server.version(), Some("26.3"));
    assert_eq!(fabric.server.build(), Some(&Build::Loader("0.20.1".into())));
    assert_eq!(fabric.server.type_spec(), "fabric@26.3+0.20.1");
    assert_eq!(fabric.server.installer.as_deref(), Some("1.1.2"));
    assert_eq!(fabric.mods.len(), 1);
    assert!(fabric.plugins.is_empty());
    assert!(!fabric.server.is_custom());
    for (spec, kind) in [
        ("folia@26.3", ServerType::Folia),
        ("purpur@26.3#2662", ServerType::Purpur),
        ("velocity@3.5.1", ServerType::Velocity),
        ("fabric@26.3", ServerType::Fabric),
    ] {
        let text = if kind == ServerType::Velocity {
            format!("[server]\ntype = \"{spec}\"\n")
        } else {
            format!("[server]\ntype = \"{spec}\"\neula = true\n")
        };
        let r = Recipe::from_toml(&text, None).unwrap();
        r.validate_for_build(None).unwrap();
        assert_eq!(r.server.kind, kind);
        assert_eq!(r.server.type_spec(), spec);
        assert!(r.server.eula_accepted());
    }
    let e = parse_error("[server]\ntype = \"fabric@26.3+\"\neula = true\n");
    assert!(e.contains("the loader after '+' is missing"), "{e}");
}

#[test]
fn a_custom_jar_takes_a_bare_type_and_jar_or_url() {
    let jar = Recipe::from_toml(
        "[server]\ntype = \"paper\"\njar = \"server/my-fork.jar\"\neula = true\n",
        None,
    )
    .unwrap();
    jar.validate_for_build(None).unwrap();
    assert_eq!(jar.server.source, ServerSource::Jar("server/my-fork.jar".into()));
    assert!(jar.server.is_custom());
    assert_eq!(jar.server.type_spec(), "paper");
    assert_eq!((jar.server.version(), jar.server.build()), (None, None));

    let text = format!(
        "[server]\ntype = \"vanilla\"\nurl = \"https://example.org/server.jar\"\nsha256 = \"{H}\"\neula = true\n\
         seed_files = [{{ dest = \"libraries/x.jar\", url = \"https://example.org/x.jar\", sha256 = \"{H}\" }}]\n"
    );
    let url = Recipe::from_toml(&text, None).unwrap();
    url.validate_for_build(None).unwrap();
    assert_eq!(url.server.kind, ServerType::Vanilla);
    assert_eq!(
        url.server.source,
        ServerSource::Url("https://example.org/server.jar".into())
    );
    assert_eq!(url.server.type_spec(), "vanilla");
    assert_eq!(url.server.seed_files[0].dest, "libraries/x.jar");

    let velocity =
        Recipe::from_toml("[server]\ntype = \"velocity\"\njar = \"velocity.jar\"\n", None).unwrap();
    velocity.validate_for_build(None).unwrap();
    assert!(velocity.server.eula_accepted(), "a proxy needs no EULA");

    for (text, needle) in [
        (
            "[server]\ntype = \"paper@26.3\"\njar = \"x.jar\"\neula = true\n",
            "a custom jar (jar or url) takes a bare type: type = \"paper\" (one of paper, vanilla, velocity)",
        ),
        (
            "[server]\ntype = \"paper\"\njar = \"x.jar\"\nurl = \"https://e.org/x.jar\"\neula = true\n",
            "server: give either jar or url, not both",
        ),
        (
            "[server]\ntype = \"paper\"\neula = true\n",
            "or a custom jar: jar = \"<path>\" or url + sha256",
        ),
        (
            "[server]\ntype = \"paper\"\njar = \"x.jar\"\neula = true\nflavor = 1\n",
            "unknown field `flavor`",
        ),
    ] {
        let e = parse_error(text);
        assert!(e.contains(needle), "{needle}: {e}");
    }
}

#[test]
fn custom_jars_are_validated() {
    for (text, needle) in [
        (
            "[server]\ntype = \"paper\"\njar = \" \"\neula = true\n",
            "server.jar: must not be empty",
        ),
        (
            "[server]\ntype = \"paper\"\njar = \"../x.jar\"\neula = true\n",
            "server.jar: \"../x.jar\" must be a relative path inside the recipe directory",
        ),
        (
            "[server]\ntype = \"paper\"\nurl = \"ftp://e.org/x.jar\"\neula = true\n",
            "server.url: must be http(s)",
        ),
        (
            "[server]\ntype = \"paper\"\nurl = \"https://e.org/x.jar\"\neula = true\n",
            "server.sha256: required with url",
        ),
        (
            "[server]\ntype = \"folia\"\njar = \"x.jar\"\neula = true\n",
            "server.type: a custom jar runs as one of paper, vanilla, velocity (a Folia fork with \
             its own jar is type = \"paper\"), not Folia",
        ),
        (
            "[server]\ntype = \"purpur\"\njar = \"x.jar\"\neula = true\n",
            "not Purpur",
        ),
        (
            "[server]\ntype = \"fabric\"\njar = \"x.jar\"\neula = true\n",
            "not Fabric",
        ),
        (
            "[server]\ntype = \"paper\"\njar = \"x.jar\"\ninstaller = \"1.1.2\"\neula = true\n",
            "server.installer: only fabric takes an installer version",
        ),
        (
            "[server]\ntype = \"forge\"\njar = \"x.jar\"\neula = true\n",
            "unknown server software \"forge\"",
        ),
    ] {
        let p = problems_of(text);
        assert!(p.contains(needle), "{needle}: {p}");
    }
    // An unknown software is reported once, not again as a bad custom type.
    let p = problems_of("[server]\ntype = \"forge\"\njar = \"x.jar\"\neula = true\n");
    assert!(!p.contains("custom jar runs as"), "{p}");
}

#[test]
fn managed_versions_builds_loaders_and_installers_are_checked() {
    for (text, needle) in [
        (
            "[server]\ntype = \"vanilla@26.3\"\neula = true\n",
            "server.type: Vanilla has no managed builds; a vanilla server runs a custom jar",
        ),
        (
            "[server]\ntype = \"velocity@3/5\"\n",
            "server.type: \"3/5\" is not a Velocity version (e.g. \"velocity@3.5.1\")",
        ),
        (
            "[server]\ntype = \"folia@26/3\"\neula = true\n",
            "is not a Folia version (e.g. \"folia@26.3\")",
        ),
        (
            "[server]\ntype = \"paper@26.3+0.20.1\"\neula = true\n",
            "server.type: \"+0.20.1\" names a Fabric loader; Paper pins a build with \"#<build>\"",
        ),
        (
            "[server]\ntype = \"fabric@26.3#5\"\neula = true\n",
            "server.type: Fabric has no build numbers; pin its loader with \
             \"fabric@26.3+<loader>\" (not \"#5\")",
        ),
        (
            "[server]\ntype = \"fabric@26.3+0/1\"\neula = true\n",
            "server.type: \"0/1\" is not a Fabric loader version",
        ),
        (
            "[server]\ntype = \"fabric@26.3\"\ninstaller = \"1/2\"\neula = true\n",
            "server.installer: \"1/2\" is not a Fabric installer version",
        ),
        (
            "[server]\ntype = \"purpur@26.3\"\ninstaller = \"1.1.2\"\neula = true\n",
            "server.installer: only fabric takes an installer version",
        ),
        (
            "[server]\ntype = \"fabric\"\njar = \"x.jar\"\ninstaller = \"1.1.2\"\neula = true\n",
            "server.installer: a custom jar has no installer",
        ),
    ] {
        let p = problems_of(text);
        assert!(p.contains(needle), "{needle}: {p}");
    }
}

#[test]
fn seed_files_belong_to_a_custom_jar_and_are_checked() {
    let seed = |dest: &str, url: &str| format!("{{ dest = \"{dest}\", url = \"{url}\", sha256 = \"{H}\" }}");
    let managed = format!(
        "[server]\ntype = \"paper@26.3\"\neula = true\nseed_files = [{}]\n",
        seed("cache/x.jar", "https://e.org/x.jar")
    );
    let p = problems_of(&managed);
    assert!(
        p.contains("server.seed_files: only a custom jar (jar or url) takes seed files"),
        "{p}"
    );
    let custom = format!(
        "[server]\ntype = \"paper\"\njar = \"p.jar\"\neula = true\nseed_files = [{}, {}, {}, {}, {}, {}]\n",
        seed("cache/a.jar", "ftp://e.org/a.jar"),
        seed("../a.jar", "https://e.org/a.jar"),
        seed("eula.txt", "https://e.org/a.jar"),
        seed("paper.jar", "https://e.org/a.jar"),
        seed("cache/b.jar", "https://e.org/b.jar"),
        seed("./cache//b.jar", "https://e.org/b.jar"),
    );
    let p = problems_of(&custom);
    for needle in [
        "server.seed_files[0].url: must be http(s)",
        "server.seed_files[1].dest: must be a relative path inside the server dir",
        "server.seed_files[2].dest: \"eula.txt\" is written by Propel",
        "server.seed_files[3].dest: \"paper.jar\" is written by Propel",
        "server.seed_files[5].dest: duplicate \"cache/b.jar\"",
    ] {
        assert!(p.contains(needle), "{needle}: {p}");
    }
    assert!(!p.contains("seed_files[4]"), "{p}");
    let e = parse_error(&format!(
        "[server]\ntype = \"paper\"\njar = \"p.jar\"\neula = true\n\
         seed_files = [{{ dest = \"a\", url = \"https://e.org/a\", sha256 = \"{H}\", mode = 1 }}]\n"
    ));
    assert!(e.contains("unknown field `mode`"), "{e}");
}

#[test]
fn velocity_takes_its_own_config_and_none_of_a_minecraft_servers() {
    let ok = Recipe::from_toml(
        r#"[server]
type = "velocity@3.5.1"
plugins = ["modrinth:luckperms@5.5.71"]
[server.velocity]
motd = "hi"
online-mode = true
forwarding_secret_file = "secret.txt"
[server.velocity.servers]
lobby = "172.16.1.1:25565"
try = ["lobby"]
"#,
        None,
    )
    .unwrap();
    ok.validate_for_build(None).unwrap();
    assert_eq!(ok.server.forwarding_secret_file.as_deref(), Some("secret.txt"));
    assert!(
        !ok.server.velocity.contains_key(SECRET_FILE_KEY),
        "taken out of the table"
    );
    assert!(ok.online_mode(), "a proxy's online-mode is its velocity.toml's");
    assert!(!ok.warmup_join(), "a proxy has no world to join");
    let offline = Recipe::from_toml("[server]\ntype = \"velocity@3.5.1\"\n", None).unwrap();
    assert!(!offline.online_mode());
    let not_bool = Recipe::from_toml(
        "[server]\ntype = \"velocity@3.5.1\"\n[server.velocity]\nonline-mode = \"yes\"\n",
        None,
    )
    .unwrap();
    assert!(!not_bool.online_mode());

    let p = problems_of(
        r#"[server]
type = "velocity@3.5.1"
eula = true
[server.properties]
motd = "x"
[server.velocity]
bind = "0.0.0.0:1"
forwarding-secret-file = "f"
forwarding-secret = "s"
config-version = "2.9"
try = ["lobby"]
when = 1979-05-27T07:32:00Z
big = 9007199254740993
nan = nan
list = [1, 9007199254740993]
forwarding_secret_file = "../secret"
[server.velocity.advanced]
deep = 1979-05-27
[world]
path = "w"
[snapshot]
warmup_join = true
"#,
    );
    for needle in [
        "server.eula: Velocity is a proxy, not a Minecraft server",
        "server.properties: Velocity has no server.properties; configure it under [server.velocity]",
        "server.velocity.bind: set by Propel — the proxy always listens on 0.0.0.0:25565",
        "server.velocity.forwarding-secret-file: set by Propel",
        "server.velocity.forwarding-secret: set by Propel",
        "server.velocity.config-version: set by Propel",
        "server.velocity.try: belongs under servers",
        "server.velocity.when: a date-time is not a velocity.toml value",
        "server.velocity.advanced.deep: a date-time",
        "server.velocity.big: 9007199254740993 is out of range",
        "server.velocity.list[1]: 9007199254740993 is out of range",
        "server.velocity.nan: NaN is not a finite number",
        "server.velocity.forwarding_secret_file: \"../secret\" must be a relative path",
        "world: Velocity is a proxy and has no world; remove [world]",
        "snapshot.warmup_join: Velocity is a proxy, with no world to join",
    ] {
        assert!(p.contains(needle), "{needle}: {p}");
    }
    assert!(!p.contains("level-name"), "no world-name checks for a proxy: {p}");
    assert!(!p.contains("list[0]"), "{p}");
    let e =
        parse_error("[server]\ntype = \"velocity@3.5.1\"\n[server.velocity]\nforwarding_secret_file = 3\n");
    assert!(
        e.contains("server.velocity.forwarding_secret_file: must be a path string"),
        "{e}"
    );
}

#[test]
fn velocity_config_is_refused_on_a_minecraft_server_and_cross_type_lists_too() {
    for (text, needle) in [
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\n[server.velocity]\nmotd = \"x\"\n",
            "server.velocity: only a velocity proxy takes [server.velocity], not Paper",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\n[server.velocity]\nforwarding_secret_file = \"s\"\n",
            "server.velocity: only a velocity proxy takes",
        ),
        (
            "[server]\ntype = \"fabric@26.3\"\neula = true\nplugins = [\"modrinth:luckperms@5.5.71\"]\n",
            "plugins: Fabric loads mods, not plugins; use mods = […]",
        ),
        (
            "[server]\ntype = \"vanilla\"\njar = \"v.jar\"\neula = true\nplugins = [\"./plugins\"]\n",
            "plugins: Vanilla loads no plugins",
        ),
        (
            "[server]\ntype = \"paper@26.3\"\neula = true\nmods = [\"modrinth:lithium@1\"]\n",
            "mods: only fabric loads mods, not Paper",
        ),
        (
            "[server]\ntype = \"velocity@3.5.1\"\nmods = [\"./mods\"]\n",
            "mods: only fabric loads mods, not Velocity",
        ),
    ] {
        let p = problems_of(text);
        assert!(p.contains(needle), "{needle}: {p}");
    }
}

#[test]
fn mods_have_the_plugins_shorthand_and_its_checks() {
    let under = Recipe::from_toml(
        "[server]\ntype = \"fabric@26.3\"\neula = true\nmods = [\"./mods\", \"modrinth:lithium@0.15.0\"]\n",
        None,
    )
    .unwrap();
    let top = Recipe::from_toml(
        "mods = [\"./mods\", \"modrinth:lithium@0.15.0\"]\n[server]\ntype = \"fabric@26.3\"\neula = true\n",
        None,
    )
    .unwrap();
    assert_eq!(under, top);
    assert_eq!(
        under.mods,
        [
            Plugin::Path {
                path: "./mods".into()
            },
            Plugin::Modrinth {
                project: "lithium".into(),
                version: "0.15.0".into()
            }
        ]
    );
    let e =
        parse_error("mods = [\"./a\"]\n[server]\ntype = \"fabric@26.3\"\neula = true\nmods = [\"./b\"]\n");
    assert!(
        e.contains("mods: given both under [server] and at the top level; keep one"),
        "{e}"
    );
    let e = parse_error("[server]\ntype = \"fabric@26.3\"\neula = true\nmods = \"./a\"\n");
    assert!(e.contains("mods: must be a list"), "{e}");
    let e = parse_error("[server]\ntype = \"fabric@26.3\"\neula = true\nmods = [\"https://e.org/a.jar\"]\n");
    assert!(
        e.contains("mods[0]: plugin \"https://e.org/a.jar\": a URL plugin needs its sha256"),
        "{e}"
    );
    let p = problems_of(&format!(
        "[server]\ntype = \"fabric@26.3\"\neula = true\n\
         [[mods]]\nsource = \"modrinth\"\nproject = \" \"\nversion = \"1\"\n\
         [[mods]]\nsource = \"url\"\nurl = \"ftp://e.org/a.jar\"\nsha256 = \"{H}\"\n\
         [[mods]]\nsource = \"path\"\npath = \" \"\n\
         [[mods]]\nsource = \"path\"\npath = \"/abs\"\n"
    ));
    for needle in [
        "mods[0]: modrinth needs project and an exact version",
        "mods[1].url: must be http(s)",
        "mods[2].path: must not be empty",
        "mods[3].path: \"/abs\" must be a relative path",
    ] {
        assert!(p.contains(needle), "{needle}: {p}");
    }
    // A top-level non-list `mods` nothing rewrote is the deserializer's to refuse.
    let e = parse_error("mods = 3\n[server]\ntype = \"fabric@26.3\"\neula = true\n");
    assert!(e.contains("invalid type"), "{e}");
}

#[test]
fn the_eula_rules_follow_the_type() {
    // A proxy needs no `eula` key at parse time, a Minecraft server does.
    Recipe::from_toml("[server]\ntype = \"velocity@3.5.1\"\n", None).unwrap();
    Recipe::from_toml("[server]\ntype = \"velocity\"\njar = \"v.jar\"\n", None).unwrap();
    // With no [server] table there is nothing to check: the deserializer names what's missing.
    for (text, needle) in [
        ("schema = 1\n", "missing field `server`"),
        ("server = 3\n", "expected struct ServerToml"),
    ] {
        let e = parse_error(text);
        assert!(!e.contains(EULA_MISSING), "{e}");
        assert!(e.contains(needle), "{e}");
    }
    for text in [
        "[server]\ntype = \"fabric@26.3\"\n",
        "[server]\ntype = \"vanilla\"\njar = \"v.jar\"\n",
        "[server]\ntype = 3\n",
    ] {
        let e = parse_error(text);
        assert!(e.contains(EULA_MISSING), "{text}: {e}");
    }
    // eula = false is a problem only for a build.
    let r = Recipe::from_toml("[server]\ntype = \"folia@26.3\"\neula = false\n", None).unwrap();
    r.validate(None).unwrap();
    assert!(!r.server.eula_accepted());
    let e = r.validate_for_build(None).unwrap_err().to_string();
    assert!(e.contains(EULA_FALSE), "{e}");
    // A proxy is buildable without one.
    Recipe::from_toml("[server]\ntype = \"velocity@3.5.1\"\n", None)
        .unwrap()
        .validate_for_build(None)
        .unwrap();
}

#[test]
fn variant_recipes_round_trip_through_toml_and_json() {
    for text in [
        "[server]\ntype = \"fabric@26.3+0.20.1\"\ninstaller = \"1.1.2\"\neula = true\n\
         mods = [\"modrinth:lithium@0.15.0\"]\n"
            .to_owned(),
        "[server]\ntype = \"paper\"\njar = \"fork.jar\"\neula = true\n".to_owned(),
        format!(
            "[server]\ntype = \"vanilla\"\nurl = \"https://e.org/s.jar\"\nsha256 = \"{H}\"\neula = true\n\
             seed_files = [{{ dest = \"a/b.jar\", url = \"https://e.org/b.jar\", sha256 = \"{H}\" }}]\n"
        ),
        "[server]\ntype = \"velocity@3.5.1\"\n[server.velocity]\nmotd = \"m\"\n\
         forwarding_secret_file = \"s.txt\"\n[server.velocity.servers]\nlobby = \"172.16.1.1:25565\"\n"
            .to_owned(),
        "[server]\ntype = \"velocity@3.5.1\"\n".to_owned(),
        "[server]\ntype = \"purpur@26.3#2662\"\neula = true\n".to_owned(),
    ] {
        let r = Recipe::from_toml(&text, None).unwrap();
        let back = Recipe::from_toml(&r.to_toml(), None).unwrap();
        assert_eq!(back, r, "{}", r.to_toml());
        let json = serde_json::to_value(&r).unwrap();
        let from_json: Recipe = serde_json::from_value(json).unwrap();
        assert_eq!(from_json, r);
    }
    // A velocity table holding only the secret's file still round-trips it.
    let r = Recipe::from_toml(
        "[server]\ntype = \"velocity@3.5.1\"\n[server.velocity]\nforwarding_secret_file = \"s\"\n",
        None,
    )
    .unwrap();
    assert!(r.server.velocity.is_empty());
    assert!(
        r.to_toml().contains("forwarding_secret_file = \"s\""),
        "{}",
        r.to_toml()
    );
}

#[test]
fn destinations_are_canonical_with_forward_slashes() {
    assert_eq!(
        normalize_dest("./config//paper.yml/").as_deref(),
        Some("config/paper.yml")
    );
    // The same answer on every host: `/` is the only separator, so a Windows client never
    // accepts what the Linux daemon writes as another file (`config\paper.yml` is one name
    // there), and a `\` anywhere is refused rather than read two ways.
    for bad in [
        "",
        ".",
        "./",
        "../x",
        "a/../../x",
        "a/..",
        "/etc/x",
        "config\\paper.yml",
        "..\\x",
        "C:\\x",
        "\\x",
        "\\\\srv\\share\\x",
        "\\\\?\\C:\\x",
        "a/b\\c",
    ] {
        assert_eq!(normalize_dest(bad), None, "{bad:?}");
    }
    assert_eq!(normalize_dest("C:x").as_deref(), Some("C:x"));
    assert_eq!(normalize_dest("a/./b").as_deref(), Some("a/b"));
    let text = merge(
        minimal(),
        "[[files]]\nsrc = \"p.yml\"\ndest = 'config\\paper.yml'\n",
    );
    let e = Recipe::from_toml(&text, None)
        .and_then(|r| r.validate(None))
        .unwrap_err();
    assert!(e.to_string().contains("`/`-separated"), "{e}");
}
