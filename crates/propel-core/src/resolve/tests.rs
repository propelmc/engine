use super::*;
use crate::assets::download::tests::{Fake, Held, Reply, http, ok, status};
use crate::recipe::Recipe;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How the OS words a missing file (ENOENT / ERROR_FILE_NOT_FOUND).
const NO_SUCH_FILE: &str = if cfg!(windows) {
    "The system cannot find the"
} else {
    "No such file"
};

pub(crate) const FILL: &str = "https://fill.test/v3";
pub(crate) const MODRINTH: &str = "https://modrinth.test/v2";
const REAL_PAPER_SHA: &str = "2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364";
const REAL_PAPER_URL: &str = "https://fill-data.papermc.io/v1/objects/2279e4e07120679c8847eee24565b37494b8189b7fd9f33767a3757f2f041364/paper-26.3-273.jar";
pub(crate) const LP_URL: &str =
    "https://cdn.modrinth.com/data/Vebnzrzj/versions/b0mk8uS6/LuckPerms-Bukkit-5.5.71.jar";
/// A Paperclip-shaped jar: its download context names [`VANILLA`].
pub(crate) static PAPER: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| paperclip(b"273"));

/// A Paperclip-shaped jar told apart by `tag`, patching [`VANILLA`].
pub(crate) fn paperclip(tag: &[u8]) -> Vec<u8> {
    let ctx = format!("{}\t{VANILLA_URL}\tmojang_26.3.jar\n", Sha256Hex::of(VANILLA));
    crate::jar::tests::zip(&[
        (crate::jar::DOWNLOAD_CONTEXT, ctx.as_bytes(), true),
        ("tag", tag, false),
    ])
}
pub(crate) const VANILLA: &[u8] = b"fake vanilla jar";
pub(crate) const VANILLA_URL: &str =
    "https://piston-data.mojang.com/v1/objects/33680f5f2ac32864d6d7cf5e56a705fdb3e05f4c/server.jar";
pub(crate) const LP: &[u8] = b"fake luckperms jar";
const FOO: &[u8] = b"fake foo jar";

pub(crate) fn golden(p: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/golden/{p}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

pub(crate) fn sha512_hex(b: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha512::digest(b))
}

/// The captured Fill list with build 273's digest and size swapped for [`PAPER`]'s: the real
/// response shape, serving bytes a test can produce.
pub(crate) fn fill_stable() -> String {
    golden("fill/paper-26.3-builds-stable.json")
        .replacen(REAL_PAPER_SHA, &Sha256Hex::of(&PAPER).to_string(), 1)
        .replacen("\"size\":55322066", &format!("\"size\":{}", PAPER.len()), 1)
}

/// The captured Modrinth list with v5.5.71's sha512 and size swapped for [`LP`]'s.
pub(crate) fn modrinth_versions() -> String {
    let real: serde_json::Value =
        serde_json::from_str(&golden("modrinth/luckperms-versions-server.json")).unwrap();
    let f = &real[0]["files"][0];
    golden("modrinth/luckperms-versions-server.json")
        .replace(f["hashes"]["sha512"].as_str().unwrap(), &sha512_hex(LP))
        .replace(
            &format!("\"size\":{}", f["size"]),
            &format!("\"size\":{}", LP.len()),
        )
}

pub(crate) fn stable_url() -> String {
    format!("{FILL}/projects/paper/versions/26.3/builds?channel=STABLE")
}

pub(crate) fn lp_versions_url() -> String {
    modrinth::versions_url(MODRINTH, "luckperms")
}

struct Env {
    _d: tempfile::TempDir,
    dir: PathBuf,
    store: Store,
}

fn env() -> Env {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("proj");
    std::fs::create_dir_all(dir.join("plugins")).unwrap();
    std::fs::write(dir.join("plugins/a.jar"), b"a").unwrap();
    std::fs::write(dir.join("plugins/b.jar"), b"b").unwrap();
    std::fs::write(dir.join("plugins/notes.txt"), b"skip").unwrap();
    std::fs::create_dir_all(dir.join("test")).unwrap();
    std::fs::write(dir.join("test/config.yml"), b"watch-files: true\n").unwrap();
    std::fs::create_dir_all(dir.join("world/region")).unwrap();
    std::fs::write(dir.join("world/level.dat"), b"lvl").unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    Env { _d: d, dir, store }
}

fn full_recipe() -> Recipe {
    Recipe::from_toml(
        r#"plugins = ["./plugins", "modrinth:luckperms@5.5.71"]
[server]
type = "paper@26.3"
eula = true
[[files]]
src = "test/config.yml"
dest = "plugins/LuckPerms/config.yml"
[world]
path = "world"
"#,
        Some("proj/propel.toml"),
    )
    .unwrap()
}

fn with_url(r: &Recipe) -> Recipe {
    let mut r = r.clone();
    r.plugins.push(Plugin::Url {
        url: "https://example.org/dl/Foo-1.2.jar?x=1".into(),
        sha256: Sha256Hex::of(FOO),
    });
    r
}

pub(crate) fn online() -> Arc<Fake> {
    Fake::with(vec![
        (stable_url(), vec![ok(fill_stable().as_bytes())]),
        (REAL_PAPER_URL.into(), vec![ok(&PAPER)]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
        (lp_versions_url(), vec![ok(modrinth_versions().as_bytes())]),
        (LP_URL.into(), vec![ok(LP)]),
        ("https://example.org/dl/Foo-1.2.jar?x=1".into(), vec![ok(FOO)]),
    ])
}

fn resolve(e: &Env, t: Arc<Fake>, recipe: &Recipe, lock: Option<&Lock>, locked: bool) -> Result<Outcome> {
    resolve_uploaded(e, t, recipe, lock, locked, None)
}

fn resolve_uploaded(
    e: &Env,
    t: Arc<Fake>,
    recipe: &Recipe,
    lock: Option<&Lock>,
    locked: bool,
    inputs: Option<&UploadedInputs>,
) -> Result<Outcome> {
    let h = http(t);
    let r = Resolver {
        http: &h,
        store: &e.store,
        endpoints: Endpoints {
            fill: FILL.into(),
            modrinth: MODRINTH.into(),
            ..Endpoints::default()
        },
        backend: propel_proto::api::BackendId::Firecracker,
    };
    let mut log = Vec::new();
    r.resolve(
        &Request {
            recipe,
            dir: &e.dir,
            origin: Some("proj/propel.toml"),
            lock,
            locked,
            inputs,
        },
        &mut |m| log.push(m),
    )
}

/// Resolves `recipe` with the network down, asserting no request was even tried.
fn offline(e: &Env, recipe: &Recipe) -> Result<Outcome> {
    let t = Fake::unreachable();
    let out = resolve(e, t.clone(), recipe, None, false);
    assert!(t.urls().is_empty(), "{:?}", t.urls());
    out
}

#[test]
fn a_fresh_resolution_fetches_verifies_and_locks_everything() {
    let e = env();
    let t = online();
    let recipe = with_url(&full_recipe());
    let out = resolve(&e, t.clone(), &recipe, None, false).unwrap();
    assert!(out.lock_changed);
    assert_eq!(out.downloads, 4, "paper, its vanilla jar, luckperms, foo");
    let l = &out.lock;
    assert_eq!(
        (l.server.build, l.server.url.as_str()),
        (Some(273), REAL_PAPER_URL)
    );
    assert_eq!(l.server.sha256, Sha256Hex::of(&PAPER));
    let dests: Vec<&str> = l.plugins.iter().map(LockedPlugin::dest).collect();
    assert_eq!(
        dests,
        [
            "plugins/Foo-1.2.jar",
            "plugins/LuckPerms-Bukkit-5.5.71.jar",
            "plugins/a.jar",
            "plugins/b.jar",
        ],
        "canonical: destination order, whatever the recipe's"
    );
    match &l.plugins[1] {
        LockedPlugin::Modrinth {
            version_id,
            sha256,
            sha512,
            ..
        } => {
            assert_eq!(version_id, "b0mk8uS6");
            assert_eq!(*sha256, Sha256Hex::of(LP));
            assert_eq!(sha512.to_string(), sha512_hex(LP));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(l.files[0].dest, "plugins/LuckPerms/config.yml");
    assert!(l.world.is_some());
    assert_eq!(l.recipe_hash, out.resolved.recipe_hash());
    // Every artifact of the resolved recipe is a blob on disk with its digest.
    for a in &out.resolved.artifacts {
        let p = e.store.blob(&a.sha256);
        assert_eq!(
            crate::assets::download::sha256_file(&p).unwrap(),
            a.sha256,
            "{}",
            a.dest
        );
    }
    // The lock round-trips through TOML and rebuilds the same hash offline.
    let back = Lock::from_toml(&l.to_toml(), None).unwrap();
    assert_eq!(&back, l);
}

/// Without a lock every build resolves anew, yet a Modrinth jar that is in the store is not
/// downloaded again: its sha512, which is all the API names it by, finds it.
#[test]
fn an_unlocked_modrinth_jar_in_the_store_is_not_downloaded_again() {
    let e = env();
    let first = resolve(&e, online(), &full_recipe(), None, false).unwrap();
    let t = online();
    let again = resolve(&e, t.clone(), &full_recipe(), None, false).unwrap();
    assert_eq!(again.lock, first.lock, "the same sha256 is pinned");
    assert_eq!(again.downloads, 0);
    let mut urls = t.urls();
    urls.sort();
    let mut api = [stable_url(), lp_versions_url()];
    api.sort();
    assert_eq!(urls, api, "only the APIs were asked");
    // Its blob gone, it is fetched again.
    std::fs::remove_file(e.store.blob(&Sha256Hex::of(LP))).unwrap();
    let t = online();
    let out = resolve(&e, t.clone(), &full_recipe(), None, false).unwrap();
    assert_eq!((out.downloads, &out.lock), (1, &first.lock));
    assert!(t.urls().contains(&LP_URL.to_owned()));
}

#[test]
fn the_plugins_api_is_asked_beside_the_servers_and_the_servers_error_comes_first() {
    let e = env();
    let recipe = full_recipe();
    let run = |routes| {
        let h = Http {
            // The server's API answers only once the plugins' was asked.
            transport: Held::new(Fake::with(routes), [(stable_url(), vec![lp_versions_url()])]),
            ..http(Fake::with(vec![]))
        };
        let r = Resolver {
            http: &h,
            store: &e.store,
            endpoints: Endpoints {
                fill: FILL.into(),
                modrinth: MODRINTH.into(),
                ..Endpoints::default()
            },
            backend: propel_proto::api::BackendId::Firecracker,
        };
        let mut log = Vec::new();
        let req = Request {
            recipe: &recipe,
            dir: &e.dir,
            origin: None,
            lock: None,
            locked: false,
            inputs: None,
        };
        (r.resolve(&req, &mut |m| log.push(m)), log)
    };
    // Both fail: the server's failure is the error, whichever came back first.
    let failing = vec![
        (stable_url(), vec![status(410)]),
        (lp_versions_url(), vec![Reply::Ok(404, vec![], vec![])]),
    ];
    let err = run(failing).0.unwrap_err().to_string();
    assert!(err.contains("HTTP 410"), "{err}");
    let (out, log) = run(vec![
        (stable_url(), vec![ok(fill_stable().as_bytes())]),
        (REAL_PAPER_URL.into(), vec![ok(&PAPER)]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
        (lp_versions_url(), vec![ok(modrinth_versions().as_bytes())]),
        (LP_URL.into(), vec![ok(LP)]),
    ]);
    assert_eq!(out.unwrap().lock.plugins.len(), 3);
    // What is reported keeps the recipe's order.
    let at = |what: &str| log.iter().position(|l| l.contains(what)).unwrap();
    assert!(
        at("Resolving Paper") < at("Resolving modrinth:luckperms"),
        "{log:?}"
    );
}

/// A CDN that serves ranges: the Paperclip's context is read through them, the vanilla jar
/// downloads beside it, and the lock is the one a server without ranges gives.
#[test]
fn a_ranged_paperclip_downloads_beside_its_vanilla_jar_to_the_same_lock() {
    let plain = resolve(&env(), online(), &with_url(&full_recipe()), None, false).unwrap();
    let e = env();
    let t = online();
    t.replies
        .lock()
        .unwrap()
        .insert(REAL_PAPER_URL.into(), vec![Reply::Ranged(PAPER.clone())].into());
    let out = resolve(&e, t.clone(), &with_url(&full_recipe()), None, false).unwrap();
    assert_eq!(out.lock, plain.lock);
    assert_eq!(out.downloads, 4);
    let log = t.log.lock().unwrap().clone();
    let ranged: Vec<_> = log
        .iter()
        .filter(|(u, h)| u == REAL_PAPER_URL && h.iter().any(|(k, _)| k == "range"))
        .collect();
    assert_eq!(ranged.len(), 1, "{log:?}");
    let first_vanilla = log.iter().position(|(u, _)| u == VANILLA_URL).unwrap();
    let whole_paper = log
        .iter()
        .position(|(u, h)| u == REAL_PAPER_URL && h.is_empty())
        .unwrap();
    let lp_api = log.iter().position(|(u, _)| *u == lp_versions_url()).unwrap();
    assert!(
        lp_api < first_vanilla && lp_api < whole_paper,
        "downloads after the API calls: {log:?}"
    );

    // A jar whose whole differs from its ranges (a CDN swapping objects mid-build) is refused.
    let e = env();
    let t = online();
    // Another context in ranges than in the verified jar.
    let ctx = format!("{}\t{VANILLA_URL}\tmojang_26.3.jar\n", Sha256Hex::of(VANILLA));
    let swapped = ctx.replace(
        &Sha256Hex::of(VANILLA).to_string(),
        &Sha256Hex::of(b"x").to_string(),
    );
    let other = crate::jar::tests::zip(&[
        (crate::jar::DOWNLOAD_CONTEXT, swapped.as_bytes(), true),
        ("tag", b"273", false),
    ]);
    t.replies.lock().unwrap().insert(
        REAL_PAPER_URL.into(),
        vec![Reply::Ranged(other), ok(&PAPER)].into(),
    );
    // The vanilla jar it named is the right one's bytes under another digest: refused.
    t.replies
        .lock()
        .unwrap()
        .insert(VANILLA_URL.into(), vec![ok(b"x")].into());
    let err = resolve(&e, t, &with_url(&full_recipe()), None, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("differs from what its ranges said"), "{err}");
}

#[test]
fn a_matching_lock_pins_remote_inputs_and_needs_no_network() {
    let e = env();
    let recipe = with_url(&full_recipe());
    let first = resolve(&e, online(), &recipe, None, false).unwrap();
    // No routes: any GET panics.
    let again = resolve(&e, Fake::with(vec![]), &recipe, Some(&first.lock), false).unwrap();
    assert!(!again.lock_changed);
    assert_eq!(again.downloads, 0);
    assert_eq!(again.resolved.recipe_hash(), first.resolved.recipe_hash());
    let locked = resolve(&e, Fake::with(vec![]), &recipe, Some(&first.lock), true).unwrap();
    assert_eq!(locked.lock, first.lock);
    // A locked blob that went missing is fetched again from the locked URL and verified.
    std::fs::remove_file(e.store.blob(&Sha256Hex::of(LP))).unwrap();
    let t = Fake::with(vec![(LP_URL.into(), vec![ok(LP)])]);
    let refetched = resolve(&e, t.clone(), &recipe, Some(&first.lock), true).unwrap();
    assert_eq!(refetched.downloads, 1);
    assert_eq!(t.urls(), [LP_URL]);
}

#[test]
fn locked_refuses_every_change_and_names_it() {
    let e = env();
    let recipe = full_recipe();
    let first = resolve(&e, online(), &recipe, None, false).unwrap();
    let none = resolve(&e, Fake::with(vec![]), &recipe, None, true).unwrap_err();
    assert!(none.to_string().contains("there is no propel.lock"), "{none}");
    let lock = Path::new("proj").join("propel.lock");
    assert!(none.to_string().contains(&lock.display().to_string()), "{none}");

    std::fs::write(e.dir.join("plugins/a.jar"), b"changed").unwrap();
    let err = resolve(&e, Fake::with(vec![]), &recipe, Some(&first.lock), true).unwrap_err();
    let s = err.to_string();
    assert!(
        s.contains("--locked") && s.contains("plugins/a.jar: locked sha256"),
        "{s}"
    );
    // Without --locked the same change just updates the lock.
    let updated = resolve(&e, Fake::with(vec![]), &recipe, Some(&first.lock), false).unwrap();
    assert!(updated.lock_changed);
    assert_ne!(updated.resolved.recipe_hash(), first.resolved.recipe_hash());

    let mut more = recipe.clone();
    more.plugins.push(Plugin::Modrinth {
        project: "spark".into(),
        version: "1.10".into(),
    });
    let err = resolve(&e, Fake::with(vec![]), &more, Some(&updated.lock), true).unwrap_err();
    assert!(
        err.to_string().contains("modrinth:spark@1.10 is not locked"),
        "{err}"
    );

    let pinned = Recipe::from_toml(
        &recipe.to_toml().replace("\"paper@26.3\"", "\"paper@26.3#272\""),
        None,
    )
    .unwrap();
    let err = resolve(&e, Fake::with(vec![]), &pinned, Some(&updated.lock), true).unwrap_err();
    assert!(err.to_string().contains("paper@26.3#272 is not locked"), "{err}");

    std::fs::write(e.dir.join("plugins/c.jar"), b"c").unwrap();
    let err = resolve(&e, Fake::with(vec![]), &recipe, Some(&updated.lock), true).unwrap_err();
    assert!(err.to_string().contains("plugins/c.jar is not locked"), "{err}");
}

#[test]
fn a_pinned_build_different_from_the_lock_re_resolves() {
    let e = env();
    let recipe = full_recipe();
    let first = resolve(&e, online(), &recipe, None, false).unwrap();
    let pinned = Recipe::from_toml(
        &recipe.to_toml().replace("\"paper@26.3\"", "\"paper@26.3#272\""),
        None,
    )
    .unwrap();
    let body = golden("fill/paper-26.3-build-273.json")
        .replace("\"id\":273", "\"id\":272")
        .replacen(REAL_PAPER_SHA, &Sha256Hex::of(&paperclip(b"272")).to_string(), 1)
        .replace(
            "\"size\":55322066",
            &format!("\"size\":{}", paperclip(b"272").len()),
        );
    let url272 = REAL_PAPER_URL.to_owned();
    let t = Fake::with(vec![
        (
            format!("{FILL}/projects/paper/versions/26.3/builds/272"),
            vec![ok(body.as_bytes())],
        ),
        (url272, vec![ok(&paperclip(b"272"))]),
    ]);
    let out = resolve(&e, t, &pinned, Some(&first.lock), false).unwrap();
    assert_eq!(out.lock.server.build, Some(272));
    assert!(out.lock_changed);
}

#[test]
fn a_pinned_paper_build_in_the_store_resolves_with_no_network() {
    let e = env();
    let pinned = Recipe::from_toml("[server]\ntype = \"paper@26.3#273\"\neula = true\n", None).unwrap();
    let body = golden("fill/paper-26.3-build-273.json")
        .replacen(REAL_PAPER_SHA, &Sha256Hex::of(&PAPER).to_string(), 1)
        .replace("\"size\":55322066", &format!("\"size\":{}", PAPER.len()));
    let t = Fake::with(vec![
        (
            format!("{FILL}/projects/paper/versions/26.3/builds/273"),
            vec![ok(body.as_bytes())],
        ),
        (REAL_PAPER_URL.into(), vec![ok(&PAPER)]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
    ]);
    let first = resolve(&e, t, &pinned, None, false).unwrap();
    assert_eq!(first.downloads, 2);
    // No Fill call, no download, the same lock (its vanilla jar too).
    let again = offline(&e, &pinned).unwrap();
    assert_eq!((&again.lock, again.downloads), (&first.lock, 0));
    // The newest STABLE build is still asked for.
    let t = online();
    let latest = resolve(&e, t.clone(), &full_recipe(), None, false).unwrap();
    assert_eq!(latest.lock.server, first.lock.server);
    assert!(t.urls().contains(&stable_url()));
    assert!(!t.urls().contains(&REAL_PAPER_URL.to_owned()));
    // A recorded vanilla jar that went missing is fetched from its URL, still without Fill.
    std::fs::remove_file(e.store.blob(&Sha256Hex::of(VANILLA))).unwrap();
    let t = Fake::with(vec![(VANILLA_URL.into(), vec![ok(VANILLA)])]);
    let out = resolve(&e, t.clone(), &pinned, None, false).unwrap();
    assert_eq!((&out.lock, out.downloads), (&first.lock, 1));
    assert_eq!(t.urls(), [VANILLA_URL]);
}

#[test]
fn fill_errors_are_recipe_or_download_errors() {
    let e = env();
    // The plugins' API is asked meanwhile; whatever it says, the server's error is the one.
    let no_lp = || (lp_versions_url(), vec![Reply::Ok(404, vec![], vec![])]);
    let recipe = Recipe::from_toml("[server]\ntype = \"paper@26.3#99999\"\neula = true\n", None).unwrap();
    let t = Fake::with(vec![(
        format!("{FILL}/projects/paper/versions/26.3/builds/99999"),
        vec![Reply::Ok(
            404,
            vec![],
            golden("fill/paper-26.3-build-99999-404.json").into_bytes(),
        )],
    )]);
    let err = resolve(&e, t, &recipe, None, false).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::RecipeInvalid);
    assert!(err.to_string().contains("Paper 26.3 has no build 99999"), "{err}");

    let recipe = Recipe::from_toml("[server]\ntype = \"paper@9.9\"\neula = true\n", None).unwrap();
    let t = Fake::with(vec![(
        format!("{FILL}/projects/paper/versions/9.9/builds?channel=STABLE"),
        vec![Reply::Ok(
            404,
            vec![],
            golden("fill/paper-9.9-builds-404.json").into_bytes(),
        )],
    )]);
    let err = resolve(&e, t, &recipe, None, false).unwrap_err();
    assert!(err.to_string().contains("Paper has no version \"9.9\""), "{err}");

    let recipe = Recipe::from_toml("[server]\ntype = \"paper@26.4\"\neula = true\n", None).unwrap();
    let t = Fake::with(vec![(
        format!("{FILL}/projects/paper/versions/26.4/builds?channel=STABLE"),
        vec![ok(golden("fill/paper-26.4-builds-stable.json").as_bytes())],
    )]);
    let err = resolve(&e, t, &recipe, None, false).unwrap_err();
    assert!(
        err.to_string().contains("no STABLE build yet") && err.to_string().contains("26.4#<build>"),
        "{err}"
    );

    let t = Fake::with(vec![(stable_url(), vec![status(503)]), no_lp()]);
    let err = resolve(&e, t, &full_recipe(), None, false).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::DownloadFailed);
    let t = Fake::with(vec![(stable_url(), vec![status(403)]), no_lp()]);
    let err = resolve(&e, t, &full_recipe(), None, false).unwrap_err();
    assert!(err.to_string().contains("HTTP 403"), "{err}");
    let t = Fake::with(vec![(stable_url(), vec![ok(b"{}")]), no_lp()]);
    let err = resolve(&e, t, &full_recipe(), None, false).unwrap_err();
    assert!(err.to_string().contains("unexpected Fill builds"), "{err}");

    let mut pinned = Recipe::from_toml("[server]\ntype = \"paper@26.3\"\neula = true\n", None).unwrap();
    pinned.server.sha256 = Some(Sha256Hex([7; 32]));
    let t = Fake::with(vec![(stable_url(), vec![ok(fill_stable().as_bytes())])]);
    let err = resolve(&e, t, &pinned, None, false).unwrap_err();
    assert!(
        err.to_string().contains("server.sha256: the recipe pins"),
        "{err}"
    );

    // Fill answering a pinned request with another build is a broken mirror, not a recipe error.
    let recipe = Recipe::from_toml("[server]\ntype = \"paper@26.3#274\"\neula = true\n", None).unwrap();
    let t = Fake::with(vec![(
        format!("{FILL}/projects/paper/versions/26.3/builds/274"),
        vec![ok(golden("fill/paper-26.3-build-273.json").as_bytes())],
    )]);
    let err = resolve(&e, t, &recipe, None, false).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::DownloadFailed);
    assert!(
        err.to_string()
            .contains("asked for build 274, Fill answered build 273"),
        "{err}"
    );

    // An API response is capped: a larger one fails instead of parsing a truncated document.
    let huge = vec![b' '; (MAX_API_BODY + 1) as usize];
    let t = Fake::with(vec![(stable_url(), vec![ok(&huge)]), no_lp()]);
    let err = resolve(&e, t, &full_recipe(), None, false).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::DownloadFailed);
    assert!(err.to_string().contains("larger than 16 MiB"), "{err}");

    let mut odd = Recipe::from_toml("[server]\ntype = \"paper@26.3\"\neula = true\n", None).unwrap();
    odd.server.source = crate::recipe::ServerSource::Managed {
        version: "26/3".into(),
        build: Build::LatestStable,
    };
    let err = resolve(&e, Fake::with(vec![]), &odd, None, false).unwrap_err();
    assert!(err.to_string().contains("is not a Paper version"), "{err}");

    // A Paper jar whose bytes don't match Fill's sha256 is discarded: download_failed (exit 10).
    let t = Fake::with(vec![
        (stable_url(), vec![ok(fill_stable().as_bytes())]),
        (REAL_PAPER_URL.into(), vec![ok(b"tampered")]),
    ]);
    let err = resolve(
        &e,
        t,
        &Recipe::from_toml("[server]\ntype = \"paper@26.3\"\neula = true\n", None).unwrap(),
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::DownloadFailed);
    assert!(!e.store.blob(&Sha256Hex::of(b"tampered")).exists());
}

#[test]
fn modrinth_and_url_errors() {
    let e = env();
    let only_lp = Recipe::from_toml(
        "[server]\ntype = \"paper@26.3\"\neula = true\nplugins = [\"modrinth:luckperms@5.5.71\"]\n",
        None,
    )
    .unwrap();
    let base = || {
        vec![
            (stable_url(), vec![ok(fill_stable().as_bytes())]),
            (REAL_PAPER_URL.to_owned(), vec![ok(&PAPER)]),
            (VANILLA_URL.into(), vec![ok(VANILLA)]),
        ]
    };
    let mut routes = base();
    routes.push((lp_versions_url(), vec![Reply::Ok(404, vec![], vec![])]));
    let err = resolve(&e, Fake::with(routes), &only_lp, None, false).unwrap_err();
    assert!(
        err.to_string().contains("Modrinth has no project \"luckperms\""),
        "{err}"
    );

    let mut routes = base();
    routes.push((lp_versions_url(), vec![status(500)]));
    let err = resolve(&e, Fake::with(routes), &only_lp, None, false).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::DownloadFailed);
    let mut routes = base();
    routes.push((lp_versions_url(), vec![status(410)]));
    let err = resolve(&e, Fake::with(routes), &only_lp, None, false).unwrap_err();
    assert!(err.to_string().contains("HTTP 410"), "{err}");
    let mut routes = base();
    routes.push((lp_versions_url(), vec![ok(b"[}")]));
    let err = resolve(&e, Fake::with(routes), &only_lp, None, false).unwrap_err();
    assert!(err.to_string().contains("unexpected Modrinth"), "{err}");

    let wrong = Recipe::from_toml(&only_lp.to_toml().replace("5.5.71", "9.9.9"), None).unwrap();
    let mut routes = base();
    routes.push((lp_versions_url(), vec![ok(modrinth_versions().as_bytes())]));
    let err = resolve(&e, Fake::with(routes), &wrong, None, false).unwrap_err();
    assert!(
        err.to_string()
            .contains("plugins[0]: modrinth: luckperms has no Paper/Bukkit version"),
        "{err}"
    );

    // A jar that fails Modrinth's sha512 is discarded.
    let mut routes = base();
    routes.push((lp_versions_url(), vec![ok(modrinth_versions().as_bytes())]));
    routes.push((LP_URL.into(), vec![ok(b"fake luckperms JAR")]));
    let err = resolve(&e, Fake::with(routes), &only_lp, None, false).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::DownloadFailed);
    assert!(err.to_string().contains("sha512 mismatch"), "{err}");
    let mut routes = base();
    routes.push((lp_versions_url(), vec![ok(modrinth_versions().as_bytes())]));
    routes.push((LP_URL.into(), vec![status(404)]));
    let err = resolve(&e, Fake::with(routes), &only_lp, None, false).unwrap_err();
    assert!(err.to_string().contains("HTTP 404"), "{err}");

    let mut bad = only_lp.clone();
    bad.plugins[0] = Plugin::Modrinth {
        project: "a/b".into(),
        version: "1".into(),
    };
    let err = resolve(&e, Fake::with(base()), &bad, None, false).unwrap_err();
    assert!(err.to_string().contains("is not a Modrinth project"), "{err}");

    let mut url = only_lp.clone();
    url.plugins[0] = Plugin::Url {
        url: "https://example.org/download?id=3".into(),
        sha256: Sha256Hex([1; 32]),
    };
    let err = resolve(&e, Fake::with(base()), &url, None, false).unwrap_err();
    assert!(
        err.to_string().contains("does not end in a jar file name"),
        "{err}"
    );
    url.plugins[0] = Plugin::Url {
        url: "https://example.org/Foo.jar".into(),
        sha256: Sha256Hex([1; 32]),
    };
    let mut routes = base();
    routes.push(("https://example.org/Foo.jar".into(), vec![ok(FOO)]));
    let err = resolve(&e, Fake::with(routes), &url, None, false).unwrap_err();
    assert!(err.to_string().contains("sha256 mismatch"), "{err}");
}

#[test]
fn local_input_errors() {
    let e = env();
    let online_base = || {
        Fake::with(vec![
            (stable_url(), vec![ok(fill_stable().as_bytes())]),
            (REAL_PAPER_URL.into(), vec![ok(&PAPER)]),
            (VANILLA_URL.into(), vec![ok(VANILLA)]),
        ])
    };
    let base = "[server]\ntype = \"paper@26.3\"\neula = true\n";
    let cases = [
        (
            format!("{base}[[files]]\nsrc = \"test\"\ndest = \"x\"\n"),
            "files[0].src",
        ),
        (
            format!("{base}[[files]]\nsrc = \"nope\"\ndest = \"x\"\n"),
            &format!("files[0].src: \"nope\": {NO_SUCH_FILE}"),
        ),
        (
            format!("{base}[world]\npath = \"test/config.yml\"\n"),
            "not a directory",
        ),
        (
            format!("plugins = [\"missing\"]\n{base}"),
            &format!("plugins path: \"missing\": {NO_SUCH_FILE}"),
        ),
        (
            format!("plugins = [\"plugins/a.jar\", \"plugins\"]\n{base}"),
            "two inputs write \"plugins/a.jar\"",
        ),
    ];
    for (text, needle) in cases {
        let r = Recipe::from_toml(&text, None).unwrap();
        let err = resolve(&e, online_base(), &r, None, false).unwrap_err();
        assert!(err.to_string().contains(needle), "{needle}: {err}");
        assert!(err.to_string().contains("proj/propel.toml"), "{err}");
    }
    let eula = Recipe::from_toml("[server]\ntype = \"paper@26.3\"\neula = false\n", None).unwrap();
    let err = resolve(&e, Fake::with(vec![]), &eula, None, false).unwrap_err();
    assert!(err.to_string().contains("server.eula: must be true"), "{err}");
}

#[test]
fn url_file_names() {
    assert_eq!(
        url_file_name("https://e.org/a/Foo-1.2.jar").as_deref(),
        Some("Foo-1.2.jar")
    );
    assert_eq!(
        url_file_name("https://e.org/F+x.jar?y=1#z").as_deref(),
        Some("F+x.jar")
    );
    for bad in [
        "https://e.org/",
        "https://e.org/a.zip",
        "https://e.org/.x.jar",
        "https://e.org/a%20b.jar",
    ] {
        assert_eq!(url_file_name(bad), None, "{bad}");
    }
}

#[test]
fn lock_diffs_name_the_first_change() {
    let e = env();
    let a = resolve(&e, online(), &with_url(&full_recipe()), None, false)
        .unwrap()
        .lock;
    let mut b = a.clone();
    b.server.build = Some(274);
    assert!(
        lock_diff(&a, &b).starts_with("server: locked paper@26.3#273"),
        "{}",
        lock_diff(&a, &b)
    );
    let mut b = a.clone();
    b.plugins.remove(0);
    assert_eq!(
        lock_diff(&a, &b),
        "plugins/Foo-1.2.jar is locked but no longer in the recipe"
    );
    let mut b = a.clone();
    b.files[0].sha256 = Sha256Hex([9; 32]);
    assert!(lock_diff(&a, &b).starts_with("plugins/LuckPerms/config.yml: locked sha256"));
    let mut b = a.clone();
    b.files[0].dest = "other.yml".into();
    assert_eq!(lock_diff(&a, &b), "file other.yml is not locked");
    let mut b = a.clone();
    b.files.clear();
    assert_eq!(lock_diff(&a, &b), "a locked file is no longer in the recipe");
    let mut b = a.clone();
    b.world = None;
    assert_eq!(lock_diff(&a, &b), "[world]: the world directory changed");
    let mut b = a.clone();
    b.recipe_hash = Digest([1; 32]);
    assert!(lock_diff(&a, &b).starts_with("recipe_hash: locked"));
}

#[test]
fn reordering_the_recipe_leaves_the_lock_alone() {
    let e = env();
    let recipe = full_recipe();
    let first = resolve(&e, online(), &recipe, None, false).unwrap();
    let mut shuffled = recipe.clone();
    shuffled.plugins.reverse();
    let again = resolve(&e, online(), &shuffled, Some(&first.lock), true).unwrap();
    assert!(!again.lock_changed, "--locked accepts a reordered recipe");
    assert_eq!(again.lock, first.lock);
    // A lock written in another order (an older Propel, a hand edit) is equal too.
    let mut reordered = first.lock.clone();
    reordered.plugins.reverse();
    let again = resolve(&e, online(), &recipe, Some(&reordered), true).unwrap();
    assert!(!again.lock_changed);
}

#[cfg(unix)]
#[test]
fn local_inputs_must_live_in_the_recipe_dir() {
    let e = env();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), b"s").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), e.dir.join("leak")).unwrap();
    std::os::unix::fs::symlink(outside.path(), e.dir.join("elsewhere")).unwrap();
    let base = "[server]\ntype = \"paper@26.3\"\neula = true\n";
    for (text, needle) in [
        (
            format!("{base}[[files]]\nsrc = \"leak\"\ndest = \"x\"\n"),
            "files[0].src: \"leak\" resolves to",
        ),
        (
            format!("{base}[world]\npath = \"elsewhere\"\n"),
            "world.path: \"elsewhere\" resolves to",
        ),
    ] {
        let r = Recipe::from_toml(&text, None).unwrap();
        let online_base = Fake::with(vec![
            (stable_url(), vec![ok(fill_stable().as_bytes())]),
            (REAL_PAPER_URL.into(), vec![ok(&PAPER)]),
            (VANILLA_URL.into(), vec![ok(VANILLA)]),
        ]);
        let err = resolve(&e, online_base, &r, None, false).unwrap_err();
        assert_eq!(err.code(), propel_proto::ErrorCode::RecipeInvalid);
        assert!(err.to_string().contains(needle), "{needle}: {err}");
    }
    assert!(
        !e.store.blob(&Sha256Hex::of(b"s")).exists(),
        "nothing outside was read into a blob"
    );
}

#[cfg(unix)]
#[test]
fn a_jar_name_that_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let e = env();
    let name = std::ffi::OsStr::from_bytes(b"bad-\xff.jar");
    // Not every filesystem accepts non-UTF-8 names (APFS refuses them).
    if std::fs::write(e.dir.join("plugins").join(name), b"x").is_err() {
        return;
    }
    let r = Recipe::from_toml(
        "plugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n",
        None,
    )
    .unwrap();
    let t = Fake::with(vec![
        (stable_url(), vec![ok(fill_stable().as_bytes())]),
        (REAL_PAPER_URL.into(), vec![ok(&PAPER)]),
        (VANILLA_URL.into(), vec![ok(VANILLA)]),
    ]);
    let err = resolve(&e, t, &r, None, false).unwrap_err();
    assert!(err.to_string().contains("has no UTF-8 file name"), "{err}");
}

#[test]
fn uploaded_inputs_stand_in_for_the_recipe_directory() {
    use propel_proto::api::UploadedFile;
    // The reference: resolved from the local tree.
    let local = env();
    let recipe = full_recipe();
    let want = resolve(&local, online(), &recipe, None, false).unwrap().lock;
    // The daemon's side: another store, a directory it can't read, the inputs as blobs.
    let remote = env();
    let gone = remote.dir.with_file_name("absent");
    let remote = Env { dir: gone, ..remote };
    let up = |bytes: &[u8]| {
        let (sha, _) = remote
            .store
            .ingest(bytes, &crate::store::Check::default())
            .unwrap();
        sha.to_string()
    };
    let world_tar = {
        let mut v = Vec::new();
        world::pack(&local.dir.join("world"), &mut v).unwrap();
        v
    };
    let file = |name: &str, bytes: &[u8]| UploadedFile {
        name: name.into(),
        sha256: up(bytes),
    };
    let inputs = UploadedInputs {
        plugins: [(0, vec![file("a.jar", b"a"), file("b.jar", b"b")])].into(),
        files: [(0, up(b"watch-files: true\n"))].into(),
        world: Some(up(&world_tar)),
        ..UploadedInputs::default()
    };
    let got = resolve_uploaded(&remote, online(), &recipe, None, false, Some(&inputs)).unwrap();
    assert_eq!(
        got.lock, want,
        "the same lock (and recipe hash) as a local resolution"
    );

    // Every way an upload can be incomplete or malformed is an invalid argument naming it.
    let bad = |inputs: UploadedInputs, needle: &str| {
        let e = resolve_uploaded(&remote, online(), &recipe, None, false, Some(&inputs)).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument, "{e}");
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    };
    let with = |f: &dyn Fn(&mut UploadedInputs)| {
        let mut i = inputs.clone();
        f(&mut i);
        i
    };
    bad(with(&|i| i.plugins.clear()), "inputs.plugins[0]: missing");
    for name in ["../x.jar", "a.txt", ".hidden.jar", "", "a\\b.jar"] {
        bad(
            with(&|i| i.plugins.get_mut(&0).unwrap()[0].name = name.into()),
            "plain `.jar` file name",
        );
    }
    // `.JAR` is a jar to the client's directory scan, so to the daemon too.
    let upper = with(&|i| i.plugins.get_mut(&0).unwrap()[0].name = "A.JAR".into());
    let got = resolve_uploaded(&remote, online(), &recipe, None, false, Some(&upper)).unwrap();
    assert!(
        got.lock.plugins.iter().any(|p| p.dest() == "plugins/A.JAR"),
        "{:?}",
        got.lock.plugins
    );
    bad(
        with(&|i| i.plugins.get_mut(&0).unwrap()[0].sha256 = "zz".into()),
        "is not sha256:<64 hex digits>",
    );
    bad(
        with(&|i| i.plugins.get_mut(&0).unwrap()[0].sha256 = Sha256Hex::of(b"never").to_string()),
        "was not uploaded",
    );
    bad(with(&|i| i.files.clear()), "inputs.files[0]: missing");
    bad(with(&|i| i.world = None), "inputs.world: missing");
}

#[test]
fn a_clients_local_inputs_resolve_to_the_same_lock_on_the_daemon() {
    let local = env();
    let recipe = full_recipe();
    let want = resolve(&local, online(), &recipe, None, false).unwrap().lock;
    let scratch = local.dir.join("scratch");
    let l = uploads::local_inputs(&recipe, &local.dir, Some("proj/propel.toml"), &scratch).unwrap();
    assert!(!l.is_empty());
    // Two jars, the file, the world; `notes.txt` is not a jar.
    assert_eq!(l.uploads.len(), 4, "{:?}", l.uploads);
    assert_eq!(
        l.inputs.plugins[&0]
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["a.jar", "b.jar"]
    );
    assert!(l.uploads.iter().any(|u| u.what == "world" && u.bytes > 0));
    assert!(
        l.uploads
            .iter()
            .any(|u| u.what == "plugins[0] a.jar" && u.bytes == 1)
    );
    // The daemon: another store, the client's tree out of reach, the blobs uploaded.
    let remote = env();
    let remote = Env {
        dir: remote.dir.with_file_name("absent"),
        ..remote
    };
    for u in &l.uploads {
        let f = std::fs::File::open(&u.path).unwrap();
        let (sha, n) = remote.store.ingest(f, &crate::store::Check::default()).unwrap();
        assert_eq!((sha, n), (u.sha256, u.bytes));
    }
    let got = resolve_uploaded(&remote, online(), &recipe, None, false, Some(&l.inputs)).unwrap();
    assert_eq!(got.lock, want);
    // The packed world is scratch: gone with the inputs.
    let world = l.uploads.iter().find(|u| u.what == "world").unwrap().path.clone();
    assert!(world.exists());
    drop(l);
    assert!(!world.exists());

    // Identical content is uploaded once.
    std::fs::write(local.dir.join("test/config.yml"), b"a").unwrap();
    let r = Recipe::from_toml(
        "plugins = [\"./plugins\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n[[files]]\nsrc = \"test/config.yml\"\ndest = \"x.yml\"\n",
        None,
    )
    .unwrap();
    let l = uploads::local_inputs(&r, &local.dir, None, &scratch).unwrap();
    assert_eq!(l.uploads.len(), 2);
    assert_eq!(l.inputs.files[&0], l.inputs.plugins[&0][0].sha256);
    // None at all.
    let l = uploads::local_inputs(
        &Recipe::from_toml(crate::recipe::tests::minimal(), None).unwrap(),
        &local.dir,
        None,
        &scratch,
    )
    .unwrap();
    assert!(l.is_empty() && l.uploads.is_empty());
}

#[test]
fn a_clients_missing_local_inputs_are_recipe_errors() {
    let local = env();
    let scratch = local.dir.join("scratch");
    let bad = |toml: &str, needle: &str| {
        let r = Recipe::from_toml(toml, None).unwrap();
        let e = uploads::local_inputs(&r, &local.dir, Some("p.toml"), &scratch).unwrap_err();
        assert!(e.to_string().contains(needle), "{needle}: {e}");
    };
    let base = "[server]\ntype = \"paper@26.3\"\neula = true\n";
    bad(&format!("plugins = [\"./nope\"]\n{base}"), "nope");
    bad(
        &format!("{base}[[files]]\nsrc = \"test\"\ndest = \"x.yml\"\n"),
        "is not a file",
    );
    bad(
        &format!("{base}[[files]]\nsrc = \"../x\"\ndest = \"x.yml\"\n"),
        "files[0].src",
    );
    bad(&format!("{base}[world]\npath = \"nope\"\n"), "p.toml");
    // A file that can't be read.
    let e = uploads::local_inputs(
        &Recipe::from_toml(
            &format!("{base}[[files]]\nsrc = \"test/config.yml\"\ndest = \"x.yml\"\n"),
            None,
        )
        .unwrap(),
        &local.dir,
        None,
        &local.dir.join("test/config.yml/not-a-dir"),
    );
    assert!(e.is_ok(), "no world: the scratch dir is never touched");
}

#[test]
fn a_clients_unpackable_world_names_its_recipe() {
    let local = env();
    let scratch = local.dir.join("scratch");
    std::fs::write(local.dir.join("world.txt"), b"not a world").unwrap();
    let r = Recipe::from_toml(
        "[server]\ntype = \"paper@26.3\"\neula = true\n[world]\npath = \"world.txt\"\n",
        None,
    )
    .unwrap();
    match uploads::local_inputs(&r, &local.dir, Some("p.toml"), &scratch).unwrap_err() {
        PropelError::RecipeInvalid { path, problems } => {
            assert_eq!(path.as_deref(), Some("p.toml"));
            assert!(problems[0].contains("not a directory"), "{problems:?}");
        }
        other => panic!("{other:?}"),
    }
    // The half-written tar goes with the error.
    assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
}

/// Linux allows any bytes in a file name (APFS refuses invalid UTF-8 outright).
#[cfg(target_os = "linux")]
#[test]
fn a_clients_jar_without_a_utf8_name_is_a_recipe_error() {
    use std::os::unix::ffi::OsStrExt;
    let local = env();
    let plugins = local.dir.join("odd");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(plugins.join(std::ffi::OsStr::from_bytes(b"\xff.jar")), b"jar").unwrap();
    let r = Recipe::from_toml(
        "plugins = [\"./odd\"]\n[server]\ntype = \"paper@26.3\"\neula = true\n",
        None,
    )
    .unwrap();
    let e = uploads::local_inputs(&r, &local.dir, Some("p.toml"), &local.dir.join("scratch")).unwrap_err();
    assert!(e.to_string().contains("has no UTF-8 file name"), "{e}");
}

mod variants;
