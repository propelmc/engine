use super::*;
use crate::assets::download::Http;
use crate::assets::download::tests::{Fake, Held, Reply, http, ok, status};
use crate::digest::Sha256Hex;
use crate::lock::{LOCK_VERSION, LockedServer};
use crate::resolve::tests::{LP, LP_URL, MODRINTH, golden, modrinth_versions, sha512_hex};
use crate::resolve::{Endpoints, modrinth};
use crate::store::Store;
use propel_proto::ErrorCode;
use serde_json::{Value, json};
use std::sync::Arc;

const FOO: &[u8] = b"fake foo jar";
const FOO_URL: &str = "https://example.org/dl/Foo-1.2.jar?x=1";

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(&d.path().join("home"), &d.path().join("run"));
    (d, s)
}

fn request(server: &str, plugins: Value) -> ResolvePluginsRequest {
    serde_json::from_value(json!({"server_type": server, "plugins": plugins})).unwrap()
}

fn run(store: &Store, http: &Http, req: &ResolvePluginsRequest) -> Result<ResolvePluginsResponse> {
    let r = Resolver {
        http,
        store,
        endpoints: Endpoints {
            modrinth: MODRINTH.into(),
            ..Endpoints::default()
        },
        backend: propel_proto::api::BackendId::Firecracker,
    };
    r.plugins(&PluginList::parse(req)?)
}

fn resolve(store: &Store, t: &Arc<Fake>, req: &ResolvePluginsRequest) -> Result<ResolvePluginsResponse> {
    run(store, &http(t.clone()), req)
}

/// (filename, bare sha256, bytes) of each.
fn jars(r: &ResolvePluginsResponse) -> Vec<(&str, Sha256Hex, u64)> {
    r.plugins
        .iter()
        .map(|p| {
            let sha: crate::digest::Digest = p.sha256.parse().expect("prefixed");
            (p.filename.as_str(), sha.into(), p.bytes)
        })
        .collect()
}

/// Project `name`'s versions (the captured LuckPerms list, its newest one's file swapped for
/// `jar`), and where that jar is.
fn project(name: &str, jar: &[u8]) -> (String, String) {
    let mut v: Value = serde_json::from_str(&golden("modrinth/luckperms-versions-server.json")).unwrap();
    let url = format!("https://cdn.modrinth.com/data/{name}/{name}.jar");
    let f = &mut v[0]["files"][0];
    f["url"] = json!(url);
    f["filename"] = json!(format!("{name}.jar"));
    f["size"] = json!(jar.len());
    f["hashes"]["sha512"] = json!(sha512_hex(jar));
    (v.to_string(), url)
}

fn api(name: &str) -> String {
    modrinth::versions_url(MODRINTH, name)
}

fn online() -> Arc<Fake> {
    Fake::with(vec![
        (api("luckperms"), vec![ok(modrinth_versions().as_bytes())]),
        (LP_URL.into(), vec![ok(LP)]),
        (FOO_URL.into(), vec![ok(FOO)]),
    ])
}

fn foo() -> Value {
    json!({"url": FOO_URL, "sha256": format!("sha256:{}", Sha256Hex::of(FOO))})
}

/// A lock of `kind` with these plugins (or mods).
fn lock(kind: ServerType, jars: Vec<LockedPlugin>) -> String {
    let mods = kind.takes_mods();
    let (plugins, mods) = if mods { (vec![], jars) } else { (jars, vec![]) };
    Lock {
        version: LOCK_VERSION,
        recipe_hash: crate::digest::Digest([7; 32]),
        server: LockedServer::managed(
            kind,
            "26.3",
            None,
            "https://example.org/server.jar",
            Sha256Hex([1; 32]),
        ),
        plugins,
        mods,
        secret: None,
        files: vec![],
        world: None,
    }
    .to_toml()
}

fn locked_lp(dest: &str) -> LockedPlugin {
    LockedPlugin::Modrinth {
        project: "luckperms".into(),
        version: "5.5.71".into(),
        version_id: "b0mk8uS6".into(),
        url: LP_URL.into(),
        sha512: sha512_hex(LP).parse().unwrap(),
        dest: dest.into(),
        sha256: Sha256Hex::of(LP),
        loader: None,
        game_version: None,
    }
}

#[test]
fn plugins_are_resolved_side_by_side_in_the_requests_order_and_downloaded_once() {
    let (_d, store) = store();
    let names = ["zeta", "alpha", "mid"];
    let mut routes = vec![(FOO_URL.to_owned(), vec![ok(FOO)])];
    let (mut apis, mut urls) = (vec![], vec![]);
    for n in names {
        let (versions, url) = project(n, n.as_bytes());
        routes.push((api(n), vec![ok(versions.as_bytes())]));
        routes.push((url.clone(), vec![ok(n.as_bytes())]));
        apis.push(api(n));
        urls.push(url);
    }
    let fake = Fake::with(routes);
    let waits = apis
        .iter()
        .map(|a| (a.clone(), apis.clone()))
        // The first jar is downloaded last.
        .chain([(urls[0].clone(), urls[1..].to_vec())]);
    let h = Http {
        transport: Held::new(fake.clone(), waits),
        ..http(Fake::with(vec![]))
    };
    let req = request(
        "paper@26.3#273",
        json!([
            "modrinth:zeta@5.5.71",
            foo(),
            "modrinth:alpha@5.5.71",
            "modrinth:mid@5.5.71"
        ]),
    );
    let first = run(&store, &h, &req).unwrap();
    assert_eq!(
        jars(&first),
        [
            ("zeta.jar", Sha256Hex::of(b"zeta"), 4),
            ("Foo-1.2.jar", Sha256Hex::of(FOO), 12),
            ("alpha.jar", Sha256Hex::of(b"alpha"), 5),
            ("mid.jar", Sha256Hex::of(b"mid"), 3),
        ]
    );
    for (_, sha, bytes) in jars(&first) {
        assert_eq!(std::fs::metadata(store.blob(&sha)).unwrap().len(), bytes);
    }
    // Again, without a lock: the APIs say which jars, and the store has them by their sha512.
    fake.log.lock().unwrap().clear();
    assert_eq!(resolve(&store, &fake, &req).unwrap(), first);
    let mut asked = fake.urls();
    asked.sort();
    apis.sort();
    assert_eq!(asked, apis);
    // The same plugin twice is two entries.
    let req = request("paper", json!(["modrinth:mid@5.5.71", "modrinth:mid@5.5.71"]));
    let twice = resolve(&store, &fake, &req).unwrap();
    assert_eq!(
        twice.plugins,
        [first.plugins[3].clone(), first.plugins[3].clone()]
    );
}

/// A build refuses them too: both would be `plugins/Foo-1.2.jar`.
#[test]
fn two_different_jars_of_one_name_are_refused() {
    let (_d, store) = store();
    let other = "https://mirror.example.org/Foo-1.2.jar";
    let t = Fake::with(vec![
        (FOO_URL.into(), vec![ok(FOO)]),
        (other.into(), vec![ok(b"another foo")]),
    ]);
    let list = |sha: Sha256Hex| json!([foo(), {"url": other, "sha256": sha.to_string()}]);
    let e = resolve(&store, &t, &request("paper", list(Sha256Hex::of(b"another foo")))).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RecipeInvalid);
    assert!(
        e.to_string()
            .contains("two different plugins write \"plugins/Foo-1.2.jar\""),
        "{e}"
    );
    // The same jar from two places is one jar.
    let r = resolve(&store, &t, &request("paper", list(Sha256Hex::of(FOO)))).unwrap();
    assert_eq!(r.plugins[0], r.plugins[1]);
}

/// The order of the request decides what is reported, so a failure makes every later answer
/// worthless: an outage costs one plugin's tries, not every plugin's.
#[test]
fn no_api_is_asked_for_what_comes_after_a_failure() {
    let (_d, store) = store();
    let names: Vec<String> = (0..12).map(|i| format!("p{i:02}")).collect();
    let plugins: Vec<String> = names.iter().map(|n| format!("modrinth:{n}@5.5.71")).collect();
    let req = request("paper", json!(plugins));
    for (first, code) in [
        (status(404), ErrorCode::RecipeInvalid),
        (status(503), ErrorCode::DownloadFailed),
    ] {
        let t = Fake::with(names.iter().map(|n| (api(n), vec![first.clone()])).collect());
        let e = resolve(&store, &t, &req).unwrap_err();
        assert_eq!(e.code(), code);
        let s = e.to_string();
        assert!(s.contains("p00") && !s.contains("no longer needed"), "{s}");
        // Those asked for beside it: a thread that saw a failure takes no more.
        let asked: std::collections::BTreeSet<String> = t.urls().into_iter().collect();
        assert!(
            asked.len() <= crate::resolve::fetch::THREADS,
            "{} were asked",
            asked.len()
        );
    }
}

#[test]
fn nothing_to_resolve_asks_nobody() {
    let (_d, store) = store();
    let r = resolve(&store, &Fake::with(vec![]), &request("velocity", json!([]))).unwrap();
    assert_eq!(serde_json::to_value(r).unwrap(), json!({"plugins": []}));
}

#[test]
fn a_url_plugin_must_be_what_it_says_and_is_downloaded_once() {
    let (_d, store) = store();
    let bare = json!([{"url": FOO_URL, "sha256": Sha256Hex::of(FOO).to_string()}]);
    let r = resolve(&store, &online(), &request("purpur", bare)).unwrap();
    assert_eq!(jars(&r), [("Foo-1.2.jar", Sha256Hex::of(FOO), 12)]);
    // In the store, it needs no network.
    let again = resolve(&store, &Fake::with(vec![]), &request("purpur", json!([foo()]))).unwrap();
    assert_eq!(again, r);
    let wrong = json!([{"url": FOO_URL, "sha256": "1".repeat(64)}]);
    let e = resolve(&store, &online(), &request("purpur", wrong)).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DownloadFailed);
    assert!(e.to_string().contains("sha256 mismatch"), "{e}");
}

#[test]
fn a_lock_pins_what_it_has_and_the_rest_is_asked_for() {
    let (_d, store) = store();
    let mut req = request("paper", json!(["modrinth:luckperms@5.5.71", foo()]));
    // The lock's own file name: what it says counts, not what Modrinth would say now.
    req.lock = Some(lock(ServerType::Paper, vec![locked_lp("plugins/Pinned.jar")]));
    let t = online();
    let r = resolve(&store, &t, &req).unwrap();
    assert_eq!(
        jars(&r),
        [
            ("Pinned.jar", Sha256Hex::of(LP), LP.len() as u64),
            ("Foo-1.2.jar", Sha256Hex::of(FOO), 12)
        ]
    );
    let mut asked = t.urls();
    asked.sort();
    assert_eq!(asked, [LP_URL, FOO_URL], "the locked url, never the API");
    // A pin for another loader is none.
    let velocity = modrinth::versions_url_for(MODRINTH, "luckperms", &modrinth::VELOCITY_LOADERS, &[]);
    let t = Fake::with(vec![(velocity.clone(), vec![Reply::Ok(404, vec![], vec![])])]);
    req.server_type = "velocity".into();
    let e = resolve(&store, &t, &req).unwrap_err();
    assert_eq!((e.code(), t.urls()), (ErrorCode::RecipeInvalid, vec![velocity]));
    // Nor is one for another version.
    let t = online();
    let mut other = request("paper", json!(["modrinth:luckperms@9.9.9"]));
    other.lock = req.lock.clone();
    let e = resolve(&store, &t, &other).unwrap_err();
    assert!(e.to_string().contains("no Paper/Bukkit version \"9.9.9\""), "{e}");
    // A lock that isn't one is refused as a build refuses it.
    req.lock = Some("version = 99".into());
    let e = resolve(&store, &Fake::with(vec![]), &req).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RecipeInvalid);
    assert!(e.to_string().contains("lock version 99"), "{e}");
}

#[test]
fn offline_uses_the_lock_and_the_store_alone() {
    let (_d, store) = store();
    let offline = |plugins, lock: Option<&str>| ResolvePluginsRequest {
        lock: lock.map(str::to_owned),
        offline: true,
        ..request("paper", plugins)
    };
    let pins = lock(ServerType::Paper, vec![locked_lp("plugins/LP.jar")]);
    let both = json!(["modrinth:luckperms@5.5.71", foo()]);
    // Any GET would panic.
    let net = Fake::with(vec![]);
    let refused = |req: &ResolvePluginsRequest, url: &str, why: &str| {
        let e = resolve(&store, &net, req).unwrap_err();
        assert_eq!(e.code(), ErrorCode::DownloadFailed);
        let s = e.to_string();
        assert!(s.contains(url) && s.contains("offline") && s.contains(why), "{s}");
    };
    refused(&offline(both.clone(), Some(&pins)), LP_URL, "is not in the store");
    refused(&offline(json!([foo()]), None), FOO_URL, "is not in the store");
    let (lp, _) = store.ingest(LP, &Default::default()).unwrap();
    store.ingest(FOO, &Default::default()).unwrap();
    assert!(store.blob(&lp).is_file());
    // Stored an hour ago: the answer renews it, so a prune spares it until it is fetched.
    #[cfg(unix)]
    std::fs::File::open(store.blob(&lp))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    let r = resolve(&store, &net, &offline(both.clone(), Some(&pins))).unwrap();
    assert_eq!(
        jars(&r).iter().map(|j| j.0).collect::<Vec<_>>(),
        ["LP.jar", "Foo-1.2.jar"]
    );
    #[cfg(unix)]
    {
        let changed = std::fs::metadata(store.blob(&lp)).unwrap().modified().unwrap();
        assert!(changed.elapsed().unwrap() < std::time::Duration::from_secs(60));
    }
    // Which jar a version is, only Modrinth or a lock can say.
    refused(
        &offline(both, None),
        &api("luckperms"),
        "no lock pins modrinth:luckperms@5.5.71",
    );
}

#[test]
fn every_server_gets_the_plugins_of_its_loader() {
    let (_d, store) = store();
    let url = |server: &str, lock: Option<String>| {
        let req = ResolvePluginsRequest {
            lock,
            ..request(server, json!(["modrinth:x@1"]))
        };
        let list = PluginList::parse(&req).unwrap();
        let h = http(Fake::with(vec![]));
        let r = Resolver {
            http: &h,
            store: &store,
            endpoints: Endpoints::default(),
            backend: propel_proto::api::BackendId::Firecracker,
        };
        let url = r.modrinth_url(&list.jar_kind(), "x");
        url.rsplit_once('?')
            .unwrap()
            .1
            .replace("%22", "")
            .replace("%5B", "[")
            .replace("%5D", "]")
    };
    let paper = "loaders=[paper,bukkit,spigot,folia,purpur]";
    assert_eq!(url("paper", None), paper);
    assert_eq!(url("purpur@26.3", None), paper);
    assert_eq!(url("folia", None), "loaders=[folia]");
    assert_eq!(url("velocity@3.5.0", None), "loaders=[velocity]");
    assert_eq!(url("fabric", None), "loaders=[fabric]");
    let for_26_3 = "loaders=[fabric]&game_versions=[26.3]";
    assert_eq!(url("fabric@26.3+0.20.1", None), for_26_3);
    // A Fabric lock says which version its mods are for; another server's doesn't.
    assert_eq!(url("fabric", Some(lock(ServerType::Fabric, vec![]))), for_26_3);
    assert_eq!(
        url("fabric", Some(lock(ServerType::Paper, vec![]))),
        "loaders=[fabric]"
    );
}

#[test]
fn fabric_mods_take_their_pins_from_the_locks_mods() {
    let (_d, store) = store();
    store.ingest(LP, &Default::default()).unwrap();
    let LockedPlugin::Modrinth {
        project,
        version,
        version_id,
        url,
        sha512,
        sha256,
        ..
    } = locked_lp("")
    else {
        unreachable!()
    };
    let pin = LockedPlugin::Modrinth {
        project,
        version,
        version_id,
        url,
        sha512,
        sha256,
        dest: "mods/lp-fabric.jar".into(),
        loader: Some("fabric".into()),
        game_version: Some("26.3".into()),
    };
    let req = ResolvePluginsRequest {
        lock: Some(lock(ServerType::Fabric, vec![pin])),
        ..request("fabric", json!(["modrinth:luckperms@5.5.71"]))
    };
    let r = resolve(&store, &Fake::with(vec![]), &req).unwrap();
    assert_eq!(r.plugins[0].filename, "lp-fabric.jar");
    // For another game version it is none.
    let other = ResolvePluginsRequest {
        server_type: "fabric@26.4".into(),
        offline: true,
        ..req
    };
    let e = resolve(&store, &Fake::with(vec![]), &other).unwrap_err();
    assert!(e.to_string().contains("no lock pins"), "{e}");
}

#[test]
fn folia_refuses_a_plugin_that_does_not_support_it() {
    let (_d, store) = store();
    let jar = |yml: &str| crate::jar::tests::zip(&[("plugin.yml", yml.as_bytes(), true)]);
    for (yml, fits) in [
        ("name: A\nmain: a.A\nversion: 1\nfolia-supported: true\n", true),
        ("name: A\nmain: a.A\nversion: 1\n", false),
    ] {
        let bytes = jar(yml);
        store.ingest(&bytes[..], &Default::default()).unwrap();
        let list = json!([{"url": FOO_URL, "sha256": Sha256Hex::of(&bytes).to_string()}]);
        let net = Fake::with(vec![]);
        assert!(resolve(&store, &net, &request("paper", list.clone())).is_ok());
        match resolve(&store, &net, &request("folia", list)) {
            Ok(_) => assert!(fits),
            Err(e) => {
                assert!(!fits && e.code() == ErrorCode::RecipeInvalid, "{e}");
                assert!(e.to_string().contains("can't run on Folia"), "{e}");
            }
        }
    }
}

#[test]
fn a_failing_api_or_download_is_the_first_in_the_requests_order() {
    let (_d, store) = store();
    let req = request("paper", json!(["modrinth:aa@5.5.71", "modrinth:bb@5.5.71"]));
    let fail = |a: Reply, b: Reply| {
        let t = Fake::with(vec![(api("aa"), vec![a]), (api("bb"), vec![b])]);
        resolve(&store, &t, &req).unwrap_err()
    };
    // Every try failed: the network's fault, whatever the other says.
    for r in [status(503), Reply::Io] {
        let e = fail(r, status(404));
        assert_eq!(e.code(), ErrorCode::DownloadFailed, "{e}");
        assert!(e.to_string().contains(&api("aa")), "{e}");
    }
    let e = fail(status(404), status(503));
    assert_eq!(e.code(), ErrorCode::RecipeInvalid);
    assert!(
        e.to_string()
            .contains("plugins[0]: Modrinth has no project \"aa\""),
        "{e}"
    );
    // The jar's download.
    let (versions, url) = project("aa", b"aa");
    let t = Fake::with(vec![
        (api("aa"), vec![ok(versions.as_bytes())]),
        (url.clone(), vec![status(500)]),
    ]);
    let e = resolve(&store, &t, &request("paper", json!(["modrinth:aa@5.5.71"]))).unwrap_err();
    assert_eq!(e.code(), ErrorCode::DownloadFailed);
    assert!(e.to_string().contains(&url), "{e}");
}

#[test]
fn a_jar_name_is_never_a_path() {
    let (_d, store) = store();
    store.ingest(LP, &Default::default()).unwrap();
    for dest in [
        "plugins/../x.jar",
        "plugins/a\\..\\x.jar",
        "plugins//x.jar",
        "mods/x.jar",
        "pluginsx.jar",
        "plugins/x.txt",
        "plugins/.x.jar",
        "x.jar",
        "",
    ] {
        let req = ResolvePluginsRequest {
            lock: Some(lock(ServerType::Paper, vec![locked_lp(dest)])),
            ..request("paper", json!(["modrinth:luckperms@5.5.71"]))
        };
        let e = resolve(&store, &Fake::with(vec![]), &req).unwrap_err();
        assert_eq!(e.code(), ErrorCode::RecipeInvalid, "{dest}");
        assert!(e.to_string().contains("is not a plain jar file name"), "{e}");
    }
}

#[test]
fn a_malformed_request_is_an_invalid_argument_that_names_every_problem() {
    let cases = [
        (
            "",
            json!([]),
            "server_type: \"\" is no server software that takes plugins",
        ),
        ("bukkit", json!([]), "(paper, folia, purpur, fabric, velocity)"),
        ("vanilla", json!([]), "server_type: \"vanilla\""),
        ("sponge@1", json!([]), "server_type: \"sponge@1\""),
        (
            "paper@",
            json!([]),
            "server_type: \"paper@\": the version is missing",
        ),
        (
            "paper@26/3",
            json!([]),
            "server_type: \"26/3\" is not a Paper version",
        ),
        ("paper@26.3#x", json!([]), "the build after '#'"),
        (
            "paper",
            json!(["./a.jar"]),
            "plugins[0]: \"./a.jar\" is a local path",
        ),
        ("paper", json!(["/etc/passwd"]), "is a local path"),
        ("paper", json!([""]), "an entry is empty"),
        (
            "paper",
            json!(["modrinth:x"]),
            "expected modrinth:<project>@<exact version>",
        ),
        (
            "paper",
            json!(["modrinth:x@ "]),
            "expected modrinth:<project>@<exact version>",
        ),
        (
            "paper",
            json!(["modrinth:a/b@1"]),
            "\"a/b\" is not a Modrinth project id or slug",
        ),
        ("paper", json!(["hangar:x@1"]), "unknown source \"hangar\""),
        ("paper", json!(["https://e.org/a.jar"]), "needs its sha256"),
        (
            "paper",
            json!([{"url": "file:///a.jar", "sha256": "1".repeat(64)}]),
            "plugins[0]: url: must be http(s)",
        ),
        (
            "paper",
            json!([{"url": "https://e.org/a.zip", "sha256": "1".repeat(64)}]),
            "does not end in a jar file name",
        ),
        (
            "paper",
            json!([{"url": "https://e.org/a.jar", "sha256": "sha256:xyz"}]),
            "sha256: \"sha256:xyz\" is not sha256:<64 hex digits>",
        ),
    ];
    for (server, plugins, needle) in cases {
        let e = PluginList::parse(&request(server, plugins)).unwrap_err();
        assert_eq!(e.code(), ErrorCode::InvalidArgument, "{e}");
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    }
    let e = PluginList::parse(&request("nope", json!(["a.jar", "modrinth:x@1", "modrinth:y"]))).unwrap_err();
    let s = e.to_string();
    assert!(
        s.contains("server_type:") && s.contains("plugins[0]") && s.contains("plugins[2]"),
        "{s}"
    );
    assert!(!s.contains("plugins[1]"), "{s}");
}
