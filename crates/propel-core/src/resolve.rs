//! Recipe resolution (spec §5.3): every input of a recipe turned into a verified, content-
//! addressed blob, the [`Lock`] that records how, and the [`ResolvedRecipe`] whose hash names the
//! result.
//!
//! - **Paper, Folia, Velocity** via Fill v3 ([`fill`]): a pinned build, or the newest `STABLE`
//!   one (Velocity: `STABLE` or `RECOMMENDED`, never `BETA`); the jar is verified against Fill's
//!   sha256 and size (and the recipe's `server.sha256`, when pinned).
//! - **Purpur** via its v2 API ([`purpur`]): only a `SUCCESS` build; the md5 Purpur publishes is
//!   checked on download and the sha256 pinned on first resolve.
//! - **The Paperclips** (Paper, Folia, Purpur) carry the vanilla jar they patch in
//!   `META-INF/download-context`: it is fetched and verified on the host and seeded into
//!   `cache/`, so their bake needs no network.
//! - **Fabric** via Fabric Meta v2 ([`fabric`]) and Mojang's piston-meta ([`mojang`]): stable
//!   game, loader and installer; the launcher's sha256 is pinned on first resolve, the libraries'
//!   come from Meta (and the loader's Maven `.sha256` sidecar), the vanilla jar's is computed
//!   from Mojang's sha1-checked download (none when the store has a blob with that sha1). The
//!   launcher downloads them in the bake, which keeps egress; the build checks every file it
//!   wrote against the lock afterwards.
//! - **A pinned build the store has** ([`known`]): a numbered build, or Fabric's loader with its
//!   installer, resolves with no API call and no download once its jar was verified here, to
//!   the same lock. An unpinned one asks which build is newest, then finds that one there.
//! - **A custom jar**: a local `jar` (hashed like a `path` plugin) or a `url` with its required
//!   `sha256`, plus its `seed_files`.
//! - **Modrinth** ([`modrinth`]): an exact version → the primary jar, verified by size + sha512,
//!   and not downloaded at all when the store has a blob with that sha512.
//! - **URL**: the recipe's sha256 is required and verified.
//! - **Path**: a `.jar`, or every `*.jar` of a directory; **files** and the **world** directory
//!   (a deterministic tar, [`world`]) — all hashed from the local tree on every build.
//!
//! An existing `propel.lock` that matches the recipe pins the remote inputs, like `Cargo.lock`:
//! `latest-stable` stays on the locked build until the lock is deleted. `--locked` additionally
//! refuses any change to the lock — a remote input that isn't locked, or a local file whose hash
//! moved — so CI builds exactly what was committed.

pub mod fabric;
pub mod fetch;
pub mod fill;
pub mod known;
pub mod modrinth;
pub mod mojang;
pub mod plugins;
pub mod purpur;
pub mod uploads;
pub mod world;

use crate::assets::download::{Fail, Http, VerifyError, download_failed, parse_hex};
use crate::digest::{Digest, Sha256Hex};
use crate::lock::{
    LOCK_VERSION, Lock, LockedFile, LockedPlugin, LockedSecret, LockedServer, LockedVanilla, LockedWorld,
    paperclip_seed,
};
use crate::recipe::{Build, Plugin, Recipe, ServerSource, ServerType, expand_path_plugin, normalize_dest};
use crate::resolved::{Library, ResolvedRecipe, maven_path};
use crate::store::{Check, Store};
use crate::{PropelError, Result};
use fetch::{Fetches, Peeked};
use propel_proto::api::UploadedInputs;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Largest API response read (Fill's build list is ~55 KB; Modrinth's version lists ~100 KB).
const MAX_API_BODY: u64 = 16 << 20;

/// An API response that isn't a transport failure.
enum ApiReply {
    Ok(Vec<u8>),
    /// A non-retryable status and its body.
    Status(u16, Vec<u8>),
}

/// API answers asked for ahead of their turn ([`Resolver::ahead`]), by URL. Each is taken where the
/// recipe's order would have made the request, so progress, errors and the lock are the same as if
/// it had been made there.
#[derive(Default)]
struct Answers(HashMap<String, Result<ApiReply>>);

impl Answers {
    /// The answer for `url`, once: a second use asks again.
    fn take(&mut self, url: &str) -> Option<Result<ApiReply>> {
        self.0.remove(url)
    }
}

/// Locked jars whose sha256 a queued download pins: (index in the list, job).
type Pending = Vec<(usize, usize)>;

/// API base URLs (tests point them at a scripted transport).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub fill: String,
    pub modrinth: String,
    pub purpur: String,
    pub fabric_meta: String,
    pub fabric_maven: String,
    /// Mojang's version manifest.
    pub mojang: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            fill: fill::BASE.into(),
            modrinth: modrinth::BASE.into(),
            purpur: purpur::BASE.into(),
            fabric_meta: fabric::META.into(),
            fabric_maven: fabric::MAVEN.into(),
            mojang: mojang::MANIFEST.into(),
        }
    }
}

#[derive(Debug)]
pub struct Resolver<'a> {
    pub http: &'a Http,
    pub store: &'a Store,
    pub endpoints: Endpoints,
    /// What the server will run on ([`crate::resolved::jvm_args_on`]).
    pub backend: propel_proto::api::BackendId,
}

/// One resolution request.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub recipe: &'a Recipe,
    /// The recipe's directory: `path`, `files` and `world` are relative to it.
    pub dir: &'a Path,
    /// The recipe file, for messages.
    pub origin: Option<&'a str>,
    /// The existing `propel.lock`, if any.
    pub lock: Option<&'a Lock>,
    /// `--locked`.
    pub locked: bool,
    /// The local inputs a client uploaded as blobs (`POST /v1/snapshots`): `path` plugins, files
    /// and the packed world come from these instead of `dir`, which the daemon can't read.
    pub inputs: Option<&'a UploadedInputs>,
}

/// An uploaded input's blob, which must be in the store already (`POST /v1/blobs`).
fn uploaded_blob(store: &Store, sha: &str, what: &str) -> Result<Sha256Hex> {
    let h = Sha256Hex::from_api(sha).map_err(|e| PropelError::InvalidArgument(format!("{what}: {e}")))?;
    if !store.blob(&h).is_file() {
        return Err(PropelError::InvalidArgument(format!(
            "{what}: blob sha256:{h} was not uploaded (POST /v1/blobs first)"
        )));
    }
    Ok(h)
}

/// The jars a client uploaded for `path` plugin (or mod, `key`) `i`.
fn uploaded_jars(
    store: &Store,
    inputs: &UploadedInputs,
    key: &str,
    i: usize,
) -> Result<Vec<(String, Sha256Hex)>> {
    let what = format!("inputs.{key}[{i}]");
    let map = if key == "mods" {
        &inputs.mods
    } else {
        &inputs.plugins
    };
    let jars = u32::try_from(i)
        .ok()
        .and_then(|i| map.get(&i))
        .ok_or_else(|| PropelError::InvalidArgument(format!("{what}: missing (a `path` entry's jars)")))?;
    jars.iter()
        .map(|f| {
            // The same names the client uploads (`expand_path_plugin`): `.jar` in any case.
            if !crate::recipe::is_plain_jar_name(&f.name) {
                return Err(PropelError::InvalidArgument(format!(
                    "{what}: {:?} is not a plain `.jar` file name",
                    f.name
                )));
            }
            Ok((f.name.clone(), uploaded_blob(store, &f.sha256, &what)?))
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub resolved: ResolvedRecipe,
    pub lock: Lock,
    /// The lock differs from the existing one (or there was none): write it.
    pub lock_changed: bool,
    /// Blobs fetched over the network by this resolution.
    pub downloads: u32,
}

/// The file name a URL plugin is installed as: its last path segment.
pub fn url_file_name(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let name = path.rsplit('/').next()?;
    let ok = crate::recipe::is_plugin_jar_name(name)
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
    ok.then(|| name.to_owned())
}

fn no_jar_name(url: &str) -> String {
    format!("{url:?} does not end in a jar file name (…/Name-1.0.jar)")
}

/// Plugins or mods: where they go and which Modrinth versions fit.
struct JarKind<'a> {
    /// `plugins` or `mods` (the recipe key).
    key: &'a str,
    loaders: &'a [&'a str],
    game_versions: Vec<&'a str>,
    /// How a missing Modrinth version is described (`Paper/Bukkit`, `Velocity`, `Fabric 26.3`).
    label: String,
    /// What a locked Modrinth pin must have been resolved for to be reused.
    target: crate::lock::ModrinthTarget,
}

impl<'a> JarKind<'a> {
    /// A `kind` server's `plugins`.
    fn plugins(kind: &ServerType) -> JarKind<'a> {
        JarKind {
            key: "plugins",
            loaders: match kind {
                ServerType::Folia => &modrinth::FOLIA_LOADERS,
                ServerType::Velocity => &modrinth::VELOCITY_LOADERS,
                _ => &modrinth::SERVER_LOADERS,
            },
            game_versions: Vec::new(),
            label: match kind {
                ServerType::Folia => "Folia".into(),
                ServerType::Velocity => "Velocity".into(),
                _ => "Paper/Bukkit".into(),
            },
            target: crate::lock::ModrinthTarget::plugins(kind),
        }
    }

    /// Fabric's `mods` for game version `version`; without one, for whichever they run on.
    fn mods(version: Option<&'a str>) -> JarKind<'a> {
        JarKind {
            key: "mods",
            loaders: &modrinth::FABRIC_LOADERS,
            game_versions: version.into_iter().collect(),
            label: version.map_or("Fabric".into(), |v| format!("Fabric {v}")),
            target: crate::lock::ModrinthTarget::mods(version),
        }
    }

    fn dest(&self, file: &str) -> String {
        format!("{}/{file}", self.key)
    }
}

/// Reads an API response of at most [`MAX_API_BODY`] bytes: a longer one is an error, never a
/// silently truncated document.
fn read_body(r: impl Read) -> std::result::Result<Vec<u8>, VerifyError> {
    let mut v = Vec::new();
    r.take(MAX_API_BODY + 1)
        .read_to_end(&mut v)
        .map_err(VerifyError::Read)?;
    if v.len() as u64 > MAX_API_BODY {
        return Err(VerifyError::Mismatch(format!(
            "the response is larger than {} MiB",
            MAX_API_BODY >> 20
        )));
    }
    Ok(v)
}

/// The sha256s that finished downloads (`got`, by job) pin in `list`.
fn pin(list: &mut [LockedPlugin], pending: Pending, got: &[Sha256Hex]) {
    for (at, job) in pending {
        if let LockedPlugin::Modrinth { sha256, .. } = &mut list[at] {
            *sha256 = got[job];
        }
    }
}

/// A one-line description of the first way `new` differs from `old`.
pub fn lock_diff(old: &Lock, new: &Lock) -> String {
    if old.server != new.server {
        let (o, n) = (&old.server, &new.server);
        if o.spec() == n.spec() && o.sha256 == n.sha256 {
            return format!("server: {} — its vanilla jar or libraries changed", n.spec());
        }
        return format!(
            "server: locked {} ({}), now {} ({})",
            o.spec(),
            o.sha256,
            n.spec(),
            n.sha256
        );
    }
    for (olds, news) in [(&old.plugins, &new.plugins), (&old.mods, &new.mods)] {
        for p in news {
            match olds.iter().find(|o| o.dest() == p.dest()) {
                None => return format!("{} is not locked", p.dest()),
                Some(o) if o != p => {
                    return format!("{}: locked sha256 {}, now {}", p.dest(), o.sha256(), p.sha256());
                }
                Some(_) => {}
            }
        }
        if let Some(o) = olds.iter().find(|o| !news.iter().any(|p| p.dest() == o.dest())) {
            return format!("{} is locked but no longer in the recipe", o.dest());
        }
    }
    if old.secret != new.secret {
        return "server.velocity.forwarding_secret_file: the secret changed".into();
    }
    if old.files != new.files {
        for f in &new.files {
            match old.files.iter().find(|o| o.dest == f.dest) {
                Some(o) if o.sha256 == f.sha256 && o.src == f.src => {}
                Some(o) => return format!("{}: locked sha256 {}, now {}", f.dest, o.sha256, f.sha256),
                None => return format!("file {} is not locked", f.dest),
            }
        }
        return "a locked file is no longer in the recipe".into();
    }
    if old.world != new.world {
        return "[world]: the world directory changed".into();
    }
    format!("recipe_hash: locked {}, now {}", old.recipe_hash, new.recipe_hash)
}

/// How a recipe's `server.sha256` pin refuses server `l`, whose jar is another: whether the API,
/// the store ([`known`]), a lock or the recipe's own jar named it.
fn pin_refusal(s: &crate::recipe::Server, l: &LockedServer) -> Option<String> {
    let pin = s.sha256.filter(|pin| *pin != l.sha256)?;
    let what = match (&l.jar, l.build) {
        (Some(path), _) => format!("server.jar {path:?}"),
        (None, Some(n)) => format!("{} {} build {n}", l.kind.title(), l.version),
        (None, None) => format!("the {} launcher", l.kind.title()),
    };
    Some(format!(
        "server.sha256: the recipe pins {pin}, but {what} is {}",
        l.sha256
    ))
}

fn check_pin(
    s: &crate::recipe::Server,
    l: &LockedServer,
    invalid: &dyn Fn(String) -> PropelError,
) -> Result<()> {
    pin_refusal(s, l).map_or(Ok(()), |m| Err(invalid(m)))
}

/// The progress line of a server the store had.
fn in_store(l: &LockedServer) -> String {
    format!("{} (sha256 {}): in the store", l.spec(), l.sha256)
}

impl Resolver<'_> {
    pub fn resolve(&self, req: &Request, progress: &mut dyn FnMut(String)) -> Result<Outcome> {
        let r = req.recipe;
        r.validate_for_build(req.origin)?;
        let invalid = |msg: String| PropelError::recipe_invalid(req.origin, msg);
        let lock_origin = req.origin.map(|o| {
            crate::fsx::parent_dir(Path::new(o))
                .join(crate::lock::LOCK_FILE)
                .display()
                .to_string()
        });
        let stale = |what: String| {
            PropelError::recipe_invalid(
                lock_origin.as_deref(),
                format!(
                    "--locked: propel.lock is out of date: {what} (run `propel-engine build` without --locked to update it)"
                ),
            )
        };
        if req.locked && req.lock.is_none() {
            return Err(stale("there is no propel.lock".into()));
        }
        // Blob downloads, made at once after the API calls ([`fetch`]).
        let mut fetches = Fetches::default();

        let kind = &r.server.kind;
        let plugin_kind = JarKind::plugins(kind);
        let mod_kind = JarKind::mods(r.server.version());
        // The server, its API and the plugins' asked at once.
        let mut urls = Vec::new();
        if !req.locked {
            urls.extend(self.unlocked_urls(&plugin_kind, &r.plugins, req.lock.map(|l| &l.plugins)));
            urls.extend(self.unlocked_urls(&mod_kind, &r.mods, req.lock.map(|l| &l.mods)));
        }
        let ((server, peeked, fresh), mut answers) = self.ahead(&urls, || {
            self.server(req, progress, &invalid, &stale, &mut fetches)
        })?;
        for f in &r.server.seed_files {
            let check = Check {
                sha256: Some(f.sha256),
                ..Check::default()
            };
            fetches.want(self.store, &f.url, check);
        }
        let secret = match &r.server.forwarding_secret_file {
            None => None,
            Some(path) => Some(LockedSecret {
                path: path.clone(),
                sha256: self.local_input(
                    req,
                    path,
                    req.inputs.map(|i| i.forwarding_secret.as_deref()),
                    &format!("server.velocity.{}", crate::recipe::SECRET_FILE_KEY),
                    "inputs.forwarding_secret",
                )?,
            }),
        };

        // Plugins and mods, in recipe order.
        let (mut plugins, plugins_pending) = self.jars(
            req,
            &plugin_kind,
            &r.plugins,
            req.lock.map(|l| &l.plugins),
            progress,
            &invalid,
            &stale,
            &mut answers,
            &mut fetches,
        )?;
        let (mut mods, mods_pending) = self.jars(
            req,
            &mod_kind,
            &r.mods,
            req.lock.map(|l| &l.mods),
            progress,
            &invalid,
            &stale,
            &mut answers,
            &mut fetches,
        )?;

        // Every blob at once; then the digests first pinned by these downloads.
        let got = self.fetch_all(&fetches.jobs, progress)?;
        for (list, pending) in [(&mut plugins, plugins_pending), (&mut mods, mods_pending)] {
            pin(list, pending, &got);
        }
        if let Some(ctx) = &peeked {
            let whole = crate::jar::download_context(&self.store.blob(&server.sha256))
                .map_err(|m| download_failed(&server.url, m))?;
            fetch::confirm(ctx, whole.as_ref(), &server.url)?;
        }
        if fresh {
            // Its jar is in the store and verified: the next resolve of this build needs no API.
            known::record(self.store, self.api(&server.kind), &server);
        }
        self.check_folia(kind, &plugins, &invalid)?;

        // Files and the world: always hashed from the local tree.
        let mut files = Vec::new();
        for (i, f) in r.files.iter().enumerate() {
            if let Some(inputs) = req.inputs {
                let what = format!("inputs.files[{i}]");
                let sha = u32::try_from(i)
                    .ok()
                    .and_then(|i| inputs.files.get(&i))
                    .ok_or_else(|| PropelError::InvalidArgument(format!("{what}: missing")))?;
                files.push(LockedFile {
                    src: f.src.clone(),
                    dest: normalize_dest(&f.dest).expect("validated"),
                    sha256: uploaded_blob(self.store, sha, &what)?,
                });
                continue;
            }
            let src = crate::recipe::confine(req.dir, &f.src, &format!("files[{i}].src"), req.origin)?;
            if !src.is_file() {
                return Err(invalid(format!(
                    "files[{i}].src: {} is not a file",
                    src.display()
                )));
            }
            let (sha256, _) = self.store.put_blob_file(&src)?;
            files.push(LockedFile {
                src: f.src.clone(),
                dest: normalize_dest(&f.dest).expect("validated"),
                sha256,
            });
        }
        let world = match (&r.world, req.inputs) {
            (None, _) => None,
            (Some(w), Some(inputs)) => {
                let sha = inputs.world.as_deref().ok_or_else(|| {
                    PropelError::InvalidArgument("inputs.world: missing (the packed world's blob)".into())
                })?;
                Some(LockedWorld {
                    path: w.path.clone(),
                    sha256: uploaded_blob(self.store, sha, "inputs.world")?,
                })
            }
            (Some(w), None) => {
                let root = crate::recipe::confine(req.dir, &w.path, "world.path", req.origin)?;
                let sha256 =
                    self.store
                        .put_blob_with(|out| world::pack(&root, out))
                        .map_err(|e| match e {
                            PropelError::RecipeInvalid { problems, .. } => PropelError::RecipeInvalid {
                                path: req.origin.map(str::to_owned),
                                problems,
                            },
                            other => other,
                        })?;
                Some(LockedWorld {
                    path: w.path.clone(),
                    sha256,
                })
            }
        };

        let mut lock = Lock {
            version: LOCK_VERSION,
            recipe_hash: Digest([0; 32]),
            server,
            plugins,
            mods,
            files,
            secret,
            world,
        };
        lock.canonicalize();
        let resolution = lock.resolution(r, req.origin)?;
        let resolved = ResolvedRecipe::new_on(self.backend, r, &resolution).map_err(|e| match e {
            PropelError::RecipeInvalid { problems, .. } => PropelError::RecipeInvalid {
                path: req.origin.map(str::to_owned),
                problems,
            },
            other => other,
        })?;
        lock.recipe_hash = resolved.recipe_hash();
        // Compared in canonical order: reordering the recipe's plugins changes nothing.
        let lock_changed = req.lock.map(Lock::canonical).as_ref() != Some(&lock);
        if req.locked && lock_changed {
            return Err(stale(lock_diff(req.lock.expect("checked"), &lock)));
        }
        Ok(Outcome {
            resolved,
            lock,
            lock_changed,
            downloads: fetches.downloads,
        })
    }

    /// Folia loads only the plugins that say they support it: one that doesn't is refused here.
    fn check_folia(
        &self,
        kind: &ServerType,
        plugins: &[LockedPlugin],
        invalid: &dyn Fn(String) -> PropelError,
    ) -> Result<()> {
        if *kind != ServerType::Folia {
            return Ok(());
        }
        for p in plugins {
            crate::jar::folia_supported(&self.store.blob(&p.sha256())).map_err(|why| {
                invalid(format!(
                    "plugins: {} can't run on Folia: {why} (Folia loads only plugins whose \
                     plugin.yml or paper-plugin.yml says folia-supported: true)",
                    p.dest()
                ))
            })?;
        }
        Ok(())
    }

    /// GETs an API URL: the body of a 2xx, the status and body of a non-retryable status, or
    /// the `download_failed` once retries ran out.
    fn api_get(&self, url: &str) -> Result<ApiReply> {
        self.api_get_while(url, None)
    }

    /// [`Resolver::api_get`] that tries no more once `wanted` says `false`.
    fn api_get_while(&self, url: &str, wanted: Option<&dyn Fn() -> bool>) -> Result<ApiReply> {
        // The body is read inside the retry loop: a response that breaks off is retried.
        match self
            .http
            .download_while(url, &[("Accept", "application/json")], wanted, read_body)
        {
            Ok(body) => Ok(ApiReply::Ok(body)),
            Err(Fail::Status(r)) => {
                let status = r.status;
                Ok(ApiReply::Status(status, read_body(r.body).unwrap_or_default()))
            }
            Err(Fail::Exhausted(m)) => Err(download_failed(url, m)),
            Err(Fail::Fatal(e)) => Err(e),
        }
    }

    /// Runs `work` while `urls` are asked for on at most [`fetch::THREADS`] threads; what it gave
    /// and the answers. Its failure is the error, whatever the answers. No request starts, and
    /// none is tried again, that nobody will look at: any once `work` failed, and those after a URL
    /// that failed, which is where taking the answers in order ends.
    fn ahead<T>(&self, urls: &[String], work: impl FnOnce() -> Result<T>) -> Result<(T, Answers)> {
        let next = AtomicUsize::new(0);
        // The first URL whose answer is no longer wanted.
        let end = AtomicUsize::new(urls.len());
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..fetch::THREADS.min(urls.len()))
                .map(|_| {
                    s.spawn(|| {
                        let mut got = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::SeqCst);
                            let wanted = || i < end.load(Ordering::SeqCst);
                            if !wanted() {
                                break got;
                            }
                            let answer = self.api_get_while(&urls[i], Some(&wanted));
                            if !matches!(answer, Ok(ApiReply::Ok(_))) {
                                end.fetch_min(i, Ordering::SeqCst);
                            }
                            got.push((urls[i].clone(), answer));
                        }
                    })
                })
                .collect();
            let done = work();
            if done.is_err() {
                end.store(0, Ordering::SeqCst);
            }
            let got: Vec<_> = workers.into_iter().map(|w| w.join()).collect();
            let done = done?;
            let mut answers = Answers::default();
            for g in got {
                answers
                    .0
                    .extend(g.unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
            }
            Ok((done, answers))
        })
    }

    /// The Modrinth requests that resolving `list` beside `locked` takes, each once.
    fn unlocked_urls(
        &self,
        kind: &JarKind,
        list: &[Plugin],
        locked: Option<&Vec<LockedPlugin>>,
    ) -> Vec<String> {
        let mut urls = Vec::new();
        for p in list {
            let Plugin::Modrinth { project, .. } = p else {
                continue;
            };
            let is_locked = locked.is_some_and(|l| l.iter().any(|l| l.resolves(p, &kind.target)));
            // An invalid project is refused where its turn comes, never asked for.
            if is_locked || !modrinth::valid_project(project) {
                continue;
            }
            let url = self.modrinth_url(kind, project);
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls
    }

    fn modrinth_url(&self, kind: &JarKind, project: &str) -> String {
        modrinth::versions_url_for(
            &self.endpoints.modrinth,
            project,
            kind.loaders,
            &kind.game_versions,
        )
    }

    /// A 2xx body, else `download_failed`.
    fn api_ok(&self, url: &str) -> Result<Vec<u8>> {
        match self.api_get(url)? {
            ApiReply::Ok(b) => Ok(b),
            ApiReply::Status(status, _) => Err(download_failed(url, format!("HTTP {status}"))),
        }
    }

    /// The sha256 of a recipe-relative local input: the client's uploaded blob, or the file
    /// itself, put into the store.
    fn local_input(
        &self,
        req: &Request,
        path: &str,
        uploaded: Option<Option<&str>>,
        what: &str,
        input: &str,
    ) -> Result<Sha256Hex> {
        match uploaded {
            Some(Some(sha)) => uploaded_blob(self.store, sha, input),
            Some(None) => Err(PropelError::InvalidArgument(format!("{input}: missing"))),
            None => {
                let full = crate::recipe::confine(req.dir, path, what, req.origin)?;
                if !full.is_file() {
                    return Err(PropelError::recipe_invalid(
                        req.origin,
                        format!("{what}: {} is not a file", full.display()),
                    ));
                }
                Ok(self.store.put_blob_file(&full)?.0)
            }
        }
    }

    /// The recipe's server: locked, a pinned build the store has ([`known`]), resolved from its
    /// project, or the custom jar; its jar (and a Paperclip's or Fabric's vanilla jar) queued for
    /// the store. `true` when its project's API resolved it ([`known::record`] it once in).
    fn server(
        &self,
        req: &Request,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
        stale: &dyn Fn(String) -> PropelError,
        fetches: &mut Fetches,
    ) -> Result<(LockedServer, Option<crate::jar::DownloadContext>, bool)> {
        let s = &req.recipe.server;
        let custom = |jar: Option<String>, url: String, sha256: Sha256Hex| LockedServer {
            kind: s.kind.clone(),
            version: String::new(),
            build: None,
            loader: None,
            installer: None,
            jar,
            url,
            md5: None,
            sha256,
            vanilla: None,
            libraries: Vec::new(),
        };
        match &s.source {
            ServerSource::Jar(path) => {
                let sha256 = self.local_input(
                    req,
                    path,
                    req.inputs.map(|i| i.server_jar.as_deref()),
                    "server.jar",
                    "inputs.server_jar",
                )?;
                let server = custom(Some(path.clone()), String::new(), sha256);
                check_pin(s, &server, invalid)?;
                return Ok((server, None, false));
            }
            ServerSource::Url(url) => {
                let sha256 = s.sha256.expect("validated: url needs sha256");
                let check = Check {
                    sha256: Some(sha256),
                    ..Check::default()
                };
                fetches.want(self.store, url, check);
                return Ok((custom(None, url.clone(), sha256), None, false));
            }
            ServerSource::Managed { .. } => {}
        }
        let reusable = req
            .lock
            .map(|l| &l.server)
            .filter(|l| crate::lock::check_server(l, s).is_ok() && pin_refusal(s, l).is_none());
        let mut fresh = false;
        let mut server = match reusable {
            Some(l) => l.clone(),
            None if req.locked => return Err(stale(format!("{} is not locked", s.type_spec()))),
            None => match self.known(s) {
                Some(l) => {
                    check_pin(s, &l, invalid)?;
                    progress(in_store(&l));
                    l
                }
                None => {
                    fresh = true;
                    match s.kind {
                        ServerType::Purpur => self.purpur(req.recipe, progress, invalid, fetches)?,
                        ServerType::Fabric => self.fabric(req.recipe, progress, invalid, fetches)?,
                        _ => self.fill(req.recipe, progress, invalid)?,
                    }
                }
            },
        };
        let check = Check {
            sha256: Some(server.sha256),
            md5: server.md5.as_deref().and_then(parse_hex),
            ..Check::default()
        };
        let mut peeked = None;
        if s.kind.paper_family() && server.vanilla.is_none() {
            // The vanilla jar is named inside the Paperclip: read through ranges when the jar
            // isn't here yet, so both download at once.
            if !self.store.blob(&server.sha256).is_file() {
                match self.peek_context(&server.url, &check)? {
                    Some(Peeked::Ranges(ctx)) => peeked = Some(ctx),
                    Some(Peeked::Whole) => fetches.downloads += 1,
                    None => {
                        progress(format!("downloading {}", server.url));
                        self.fetch(&server.url, &check)?;
                        fetches.downloads += 1;
                    }
                }
            }
            server.vanilla = Some(match &peeked {
                Some(ctx) => self.vanilla_of(&server, ctx.clone())?,
                None => self.paperclip_vanilla(&server)?,
            });
        }
        fetches.want(self.store, &server.url, check);
        if let Some(v) = &server.vanilla {
            let check = Check {
                sha256: Some(v.sha256),
                sha1: v.sha1.as_deref().and_then(parse_hex),
                ..Check::default()
            };
            fetches.want(self.store, &v.url, check);
        }
        Ok((server, peeked, fresh))
    }

    /// The vanilla jar a Paperclip patches, from its `META-INF/download-context`.
    fn paperclip_vanilla(&self, server: &LockedServer) -> Result<LockedVanilla> {
        let bad = |m: String| download_failed(&server.url, m);
        let ctx = crate::jar::download_context(&self.store.blob(&server.sha256))
            .map_err(bad)?
            .ok_or_else(|| {
                bad(format!(
                    "the jar has no {} (not a Paperclip)",
                    crate::jar::DOWNLOAD_CONTEXT
                ))
            })?;
        self.vanilla_of(server, ctx)
    }

    /// The vanilla jar `ctx` names, when it is the one Propel seeds for `server`.
    fn vanilla_of(&self, server: &LockedServer, ctx: crate::jar::DownloadContext) -> Result<LockedVanilla> {
        let bad = |m: String| download_failed(&server.url, m);
        let seed = paperclip_seed(&server.version);
        if format!("cache/{}", ctx.file) != seed {
            return Err(bad(format!(
                "its download context names {:?}, not the {seed} Propel seeds",
                ctx.file
            )));
        }
        Ok(LockedVanilla {
            url: ctx.url,
            sha1: None,
            sha256: ctx.sha256,
        })
    }

    /// Plugins or mods, in recipe order.
    #[allow(clippy::too_many_arguments)]
    fn jars(
        &self,
        req: &Request,
        kind: &JarKind,
        list: &[Plugin],
        locked: Option<&Vec<LockedPlugin>>,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
        stale: &dyn Fn(String) -> PropelError,
        answers: &mut Answers,
        fetches: &mut Fetches,
    ) -> Result<(Vec<LockedPlugin>, Pending)> {
        let key = kind.key;
        let mut out = Vec::new();
        // (entry, job): a Modrinth jar whose sha256 its download pins.
        let mut pending = Vec::new();
        for (i, p) in list.iter().enumerate() {
            match p {
                Plugin::Modrinth { project, version } => {
                    let locked = locked.and_then(|l| l.iter().find(|l| l.resolves(p, &kind.target)));
                    if locked.is_none() && req.locked {
                        return Err(stale(format!("modrinth:{project}@{version} is not locked")));
                    }
                    let (entry, job) = self.modrinth_jar(
                        i, kind, project, version, locked, progress, invalid, answers, fetches,
                    )?;
                    pending.extend(job.map(|job| (out.len(), job)));
                    out.push(entry);
                }
                Plugin::Url { url, sha256 } => {
                    out.push(self.url_jar(i, kind, url, sha256, invalid, fetches)?);
                }
                Plugin::Path { path } if req.inputs.is_some() => {
                    let inputs = req.inputs.expect("checked");
                    for (name, sha256) in uploaded_jars(self.store, inputs, key, i)? {
                        out.push(LockedPlugin::Path {
                            path: path.clone(),
                            dest: kind.dest(&name),
                            sha256,
                        });
                    }
                }
                Plugin::Path { path } => {
                    for jar in expand_path_plugin(req.dir, path, req.origin)? {
                        let (sha256, _) = self.store.put_blob_file(&jar)?;
                        let name = jar.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
                            invalid(format!("{key}[{i}]: {} has no UTF-8 file name", jar.display()))
                        })?;
                        out.push(LockedPlugin::Path {
                            path: path.clone(),
                            dest: kind.dest(name),
                            sha256,
                        });
                    }
                }
            }
        }
        Ok((out, pending))
    }

    /// Entry `i`, a Modrinth jar: as `locked` pins it, else from the API. Queued when the store
    /// doesn't have it; the job comes back when only that download tells its sha256.
    #[allow(clippy::too_many_arguments)]
    fn modrinth_jar(
        &self,
        i: usize,
        kind: &JarKind,
        project: &str,
        version: &str,
        locked: Option<&LockedPlugin>,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
        answers: &mut Answers,
        fetches: &mut Fetches,
    ) -> Result<(LockedPlugin, Option<usize>)> {
        if let Some(entry) = locked {
            if let LockedPlugin::Modrinth {
                url, sha512, sha256, ..
            } = entry
            {
                let check = Check {
                    sha256: Some(*sha256),
                    sha512: Some(*sha512),
                    ..Check::default()
                };
                fetches.want(self.store, url, check);
            }
            return Ok((entry.clone(), None));
        }
        let (mut entry, check) = self.modrinth(i, kind, project, version, answers, progress, invalid)?;
        let mut job = None;
        if let LockedPlugin::Modrinth {
            url, sha512, sha256, ..
        } = &mut entry
        {
            match self.store.lookup_sha512(sha512) {
                Some(have) => *sha256 = have,
                None => job = Some(fetches.add(url, check)),
            }
        }
        Ok((entry, job))
    }

    /// Entry `i`, a jar at `url`; queued when the store doesn't have it.
    #[allow(clippy::too_many_arguments)]
    fn url_jar(
        &self,
        i: usize,
        kind: &JarKind,
        url: &str,
        sha256: &Sha256Hex,
        invalid: &dyn Fn(String) -> PropelError,
        fetches: &mut Fetches,
    ) -> Result<LockedPlugin> {
        let file = url_file_name(url)
            .ok_or_else(|| invalid(format!("{}[{i}].url: {}", kind.key, no_jar_name(url))))?;
        let check = Check {
            sha256: Some(*sha256),
            ..Check::default()
        };
        fetches.want(self.store, url, check);
        Ok(LockedPlugin::Url {
            url: url.to_owned(),
            dest: kind.dest(&file),
            sha256: *sha256,
        })
    }

    /// Paper, Folia or Velocity from Fill v3.
    fn fill(
        &self,
        r: &Recipe,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
    ) -> Result<LockedServer> {
        let kind = &r.server.kind;
        let title = kind.title();
        let project = match kind {
            ServerType::Paper => fill::PAPER,
            ServerType::Folia => fill::FOLIA,
            ServerType::Velocity => fill::VELOCITY,
            other => return Err(PropelError::internal(format!("{other} is not on Fill"))),
        };
        let v = r.server.version().unwrap_or_default();
        let build_req = r.server.build().cloned().unwrap_or(Build::LatestStable);
        if !fill::valid_version(v) {
            return Err(invalid(format!("server.type: {v:?} is not a {title} version")));
        }
        let channels = fill::release_channels(project);
        let base = &self.endpoints.fill;
        let (url, what) = match build_req {
            Build::Number(n) => (
                fill::build_url(base, project, v, n),
                format!("{title} {v} build {n}"),
            ),
            _ => (
                fill::release_builds_url(base, project, v),
                format!("{title} {v} latest {}", channels.join("/")),
            ),
        };
        progress(format!("Resolving {what} (Fill v3)"));
        let body = match self.api_get(&url)? {
            ApiReply::Ok(b) => b,
            ApiReply::Status(404, body) => {
                let e = fill::parse_error(&body).map(|e| e.error).unwrap_or_default();
                return Err(match (e.as_str(), &build_req) {
                    ("build_not_found", Build::Number(n)) => {
                        invalid(format!("server.type: {title} {v} has no build {n}"))
                    }
                    _ => invalid(format!(
                        "server.type: {title} has no version {v:?} (versions: \
                         https://fill.papermc.io/v3/projects/{project})"
                    )),
                });
            }
            ApiReply::Status(status, _) => return Err(download_failed(&url, format!("HTTP {status}"))),
        };
        let bad = |m: String| download_failed(&url, m);
        let build = match build_req {
            Build::Number(_) => fill::parse_build(&body).map_err(bad)?,
            _ => {
                let builds = fill::parse_builds(&body).map_err(bad)?;
                fill::latest(&builds, channels).cloned().ok_or_else(|| {
                    invalid(format!(
                        "server.type: {title} {v} has no {} build yet; pin one with \
                         type = \"{kind}@{v}#<build>\"",
                        channels.join(" or ")
                    ))
                })?
            }
        };
        if let Build::Number(n) = build_req {
            if build.id != n {
                return Err(bad(format!(
                    "asked for build {n}, Fill answered build {}",
                    build.id
                )));
            }
            if *kind == ServerType::Velocity && !channels.contains(&build.channel.as_str()) {
                return Err(invalid(format!(
                    "server.type: Velocity {v} build {n} is a {} build; Propel runs {} builds",
                    build.channel,
                    channels.join(" or ")
                )));
            }
        }
        let d = build.server().map_err(bad)?;
        // The size is checked on download through the sha256 (Fill's size is the same object's).
        let server = LockedServer {
            kind: kind.clone(),
            version: v.to_owned(),
            build: Some(build.id),
            loader: None,
            installer: None,
            jar: None,
            url: d.url.clone(),
            md5: None,
            sha256: d.checksums.sha256,
            vanilla: None,
            libraries: Vec::new(),
        };
        check_pin(&r.server, &server, invalid)?;
        progress(format!("{title} {v} build {} ({} bytes)", build.id, d.size));
        Ok(server)
    }

    /// Purpur from its v2 API: a `SUCCESS` build, md5-checked, its sha256 pinned.
    fn purpur(
        &self,
        r: &Recipe,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
        fetches: &mut Fetches,
    ) -> Result<LockedServer> {
        let v = r.server.version().unwrap_or_default();
        if !fill::valid_version(v) {
            return Err(invalid(format!("server.type: {v:?} is not a Purpur version")));
        }
        let pinned = match r.server.build() {
            Some(Build::Number(n)) => Some(*n),
            _ => None,
        };
        let base = &self.endpoints.purpur;
        let url = purpur::build_url(base, v, pinned);
        progress(format!(
            "Resolving Purpur {v} {} (Purpur v2)",
            pinned.map_or("latest".into(), |n| format!("build {n}"))
        ));
        let body = match self.api_get(&url)? {
            ApiReply::Ok(b) => b,
            ApiReply::Status(404, body) => {
                let e = purpur::parse_error(&body).map(|e| e.error).unwrap_or_default();
                return Err(match (e.as_str(), pinned) {
                    ("build not found", Some(n)) => {
                        invalid(format!("server.type: Purpur {v} has no build {n}"))
                    }
                    _ => invalid(format!(
                        "server.type: Purpur has no version {v:?} (versions: {base})"
                    )),
                });
            }
            ApiReply::Status(status, _) => return Err(download_failed(&url, format!("HTTP {status}"))),
        };
        let bad = |m: String| download_failed(&url, m);
        let build = purpur::parse_build(&body).map_err(bad)?;
        let id = build.id().map_err(bad)?;
        if pinned.is_some_and(|n| n != id) || build.version != v {
            return Err(bad(format!(
                "asked for {v} {}, Purpur answered {} build {id}",
                pinned.map_or("latest".into(), |n| format!("build {n}")),
                build.version
            )));
        }
        if !build.succeeded() {
            return Err(invalid(format!(
                "server.type: Purpur {v} build {id} is a failed build (result {:?}); pin a \
                 successful one with type = \"purpur@{v}#<build>\"",
                build.result
            )));
        }
        let md5 = build.md5().map_err(bad)?;
        let jar = purpur::download_url(base, v, id);
        let md5_hex = build.md5.to_ascii_lowercase();
        // The newest build may be one the store has: Purpur's md5 says it is the same jar.
        let have = self
            .recorded(&ServerType::Purpur, v, Some(id), None, None)
            .filter(|l| l.md5.as_deref() == Some(md5_hex.as_str()));
        let server = match have {
            Some(l) => l,
            None => {
                let check = Check {
                    md5: Some(md5),
                    ..Check::default()
                };
                let sha256 = self.download_blob(&jar, &check, progress)?;
                fetches.downloads += 1;
                LockedServer {
                    md5: Some(md5_hex),
                    ..LockedServer::managed(ServerType::Purpur, v, Some(id), &jar, sha256)
                }
            }
        };
        check_pin(&r.server, &server, invalid)?;
        progress(format!(
            "Purpur {v} build {id} (sha256 {}, pinned in propel.lock)",
            server.sha256
        ));
        Ok(server)
    }

    /// Fabric: stable game, loader and installer from Fabric Meta; the launcher, the libraries it
    /// downloads, and the vanilla jar.
    fn fabric(
        &self,
        r: &Recipe,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
        fetches: &mut Fetches,
    ) -> Result<LockedServer> {
        let game = r.server.version().unwrap_or_default();
        if !fill::valid_version(game) {
            return Err(invalid(format!(
                "server.type: {game:?} is not a Minecraft version"
            )));
        }
        let meta = &self.endpoints.fabric_meta;
        progress(format!("Resolving Fabric {game} (Fabric Meta v2)"));
        let versions = |what: &str| -> Result<Vec<fabric::Version>> {
            let url = fabric::versions_url(meta, what);
            fabric::parse_versions(&self.api_ok(&url)?).map_err(|m| download_failed(&url, m))
        };
        let pick = |list: &[fabric::Version], what: &str, pinned: Option<&str>| -> Result<String> {
            match pinned {
                None => fabric::latest_stable(list)
                    .map(|v| v.version.clone())
                    .ok_or_else(|| invalid(format!("Fabric Meta lists no stable {what}"))),
                Some(p) => match list.iter().find(|v| v.version == p) {
                    None => Err(invalid(format!("server.type: Fabric has no {what} {p:?}"))),
                    Some(v) if !v.stable => Err(invalid(format!(
                        "server.type: Fabric {what} {p} is not stable (Propel runs stable ones)"
                    ))),
                    Some(v) => Ok(v.version.clone()),
                },
            }
        };
        pick(&versions("game")?, "game version", Some(game))?;
        let loader = match r.server.build() {
            Some(Build::Loader(l)) => {
                if !fill::valid_version(l) {
                    return Err(invalid(format!(
                        "server.type: {l:?} is not a Fabric loader version"
                    )));
                }
                l.clone()
            }
            _ => pick(&versions("loader")?, "loader", None)?,
        };
        let pair = fabric::pair_url(meta, game, &loader);
        match self.api_get(&pair)? {
            ApiReply::Ok(b) => {
                let p = fabric::parse_pair(&b).map_err(|m| download_failed(&pair, m))?;
                if !p.loader.stable {
                    return Err(invalid(format!(
                        "server.type: Fabric loader {loader} is not stable (Propel runs stable ones)"
                    )));
                }
            }
            ApiReply::Status(400 | 404, body) => {
                return Err(invalid(match fabric::refusal(&body) {
                    fabric::Refusal::UnknownGame => {
                        format!("server.type: Fabric has no loader for Minecraft {game}")
                    }
                    fabric::Refusal::Other(m) => {
                        format!("server.type: Fabric loader {loader:?} for {game}: {m}")
                    }
                }));
            }
            ApiReply::Status(status, _) => return Err(download_failed(&pair, format!("HTTP {status}"))),
        }
        if let Some(i) = &r.server.installer
            && !fill::valid_version(i)
        {
            return Err(invalid(format!(
                "server.installer: {i:?} is not a Fabric installer version"
            )));
        }
        let installer = pick(
            &versions("installer")?,
            "installer",
            r.server.installer.as_deref(),
        )?;
        // The newest loader and installer may be a build the store has.
        if let Some(l) = self.recorded(&ServerType::Fabric, game, None, Some(&loader), Some(&installer)) {
            check_pin(&r.server, &l, invalid)?;
            progress(in_store(&l));
            return Ok(l);
        }
        let json_url = fabric::server_json_url(meta, game, &loader);
        let json =
            fabric::parse_server_json(&self.api_ok(&json_url)?).map_err(|m| download_failed(&json_url, m))?;
        let mut libraries = Vec::with_capacity(json.libraries.len());
        for lib in json.libraries {
            if maven_path(&lib.name).is_none() {
                return Err(download_failed(
                    &json_url,
                    format!("library {:?} is not Maven coordinates", lib.name),
                ));
            }
            let sha256 = match lib.sha256 {
                Some(h) => h,
                None => {
                    let url =
                        fabric::sidecar_url(&self.endpoints.fabric_maven, &lib.name).expect("checked above");
                    fabric::parse_sidecar(&self.api_ok(&url)?).map_err(|m| download_failed(&url, m))?
                }
            };
            libraries.push(Library {
                name: lib.name,
                sha256,
            });
        }
        libraries.sort();
        let launcher = fabric::launcher_url(meta, game, &loader, &installer);
        let sha256 = self.download_blob(&launcher, &Check::default(), progress)?;
        fetches.downloads += 1;
        let done = format!(
            "Fabric {game} loader {loader} installer {installer} ({} libraries)",
            libraries.len()
        );
        let mut server = LockedServer {
            kind: ServerType::Fabric,
            version: game.to_owned(),
            build: None,
            loader: Some(loader),
            installer: Some(installer),
            jar: None,
            url: launcher,
            md5: None,
            sha256,
            vanilla: None,
            libraries,
        };
        check_pin(&r.server, &server, invalid)?;
        server.vanilla = Some(self.mojang_server(game, progress, invalid, fetches)?);
        progress(done);
        Ok(server)
    }

    /// Minecraft `game`'s vanilla server jar from Mojang: sha1- and size-checked, sha256 pinned.
    fn mojang_server(
        &self,
        game: &str,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
        fetches: &mut Fetches,
    ) -> Result<LockedVanilla> {
        let url = &self.endpoints.mojang;
        let manifest = mojang::parse_manifest(&self.api_ok(url)?).map_err(|m| download_failed(url, m))?;
        let entry = manifest
            .find(game)
            .ok_or_else(|| invalid(format!("server.type: Mojang has no Minecraft version {game:?}")))?;
        let doc = self.api_ok(&entry.url)?;
        if !mojang::sha1_is(&doc, &entry.sha1) {
            return Err(download_failed(
                &entry.url,
                "the version document's sha1 is not the manifest's",
            ));
        }
        let v = mojang::parse_version(&doc).map_err(|m| download_failed(&entry.url, m))?;
        let server = v
            .downloads
            .server
            .ok_or_else(|| invalid(format!("server.type: Minecraft {game} has no server download")))?;
        let sha1 = parse_hex(&server.sha1)
            .ok_or_else(|| download_failed(&entry.url, format!("{:?} is not a sha1", server.sha1)))?;
        // A jar the store has (another Fabric loader on this game) is found by Mojang's sha1.
        let sha256 = match self.store.lookup_sha1(&sha1) {
            Some(have) => have,
            None => {
                let check = Check {
                    sha1: Some(sha1),
                    size: Some(server.size),
                    ..Check::default()
                };
                let sha256 = self.download_blob(&server.url, &check, progress)?;
                fetches.downloads += 1;
                sha256
            }
        };
        Ok(LockedVanilla {
            url: server.url,
            sha1: Some(server.sha1.to_ascii_lowercase()),
            sha256,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn modrinth(
        &self,
        i: usize,
        kind: &JarKind,
        project: &str,
        version: &str,
        answers: &mut Answers,
        progress: &mut dyn FnMut(String),
        invalid: &dyn Fn(String) -> PropelError,
    ) -> Result<(LockedPlugin, Check)> {
        let key = kind.key;
        if !modrinth::valid_project(project) {
            return Err(invalid(format!(
                "{key}[{i}].project: {project:?} is not a Modrinth project id or slug"
            )));
        }
        progress(format!("Resolving modrinth:{project}@{version}"));
        let url = self.modrinth_url(kind, project);
        let body = match answers.take(&url).unwrap_or_else(|| self.api_get(&url))? {
            ApiReply::Ok(b) => b,
            ApiReply::Status(404, _) => {
                return Err(invalid(format!(
                    "{key}[{i}]: Modrinth has no project {project:?}"
                )));
            }
            ApiReply::Status(status, _) => return Err(download_failed(&url, format!("HTTP {status}"))),
        };
        let versions = modrinth::parse_versions(&body).map_err(|m| download_failed(&url, m))?;
        let p = modrinth::pick_for(&versions, project, version, &kind.label)
            .map_err(|m| invalid(format!("{key}[{i}]: {m}")))?;
        let check = Check {
            sha512: Some(p.sha512),
            size: Some(p.size),
            ..Check::default()
        };
        // Modrinth publishes no sha256: the caller pins it, from the store or the download.
        let entry = LockedPlugin::Modrinth {
            project: project.to_owned(),
            version: version.to_owned(),
            version_id: p.version_id,
            url: p.url,
            sha512: p.sha512,
            dest: kind.dest(&p.filename),
            sha256: Sha256Hex([0; 32]),
            loader: kind.target.loader.clone(),
            game_version: kind.target.game_version.clone(),
        };
        Ok((entry, check))
    }

    fn download_blob(&self, url: &str, check: &Check, progress: &mut dyn FnMut(String)) -> Result<Sha256Hex> {
        progress(format!("downloading {url}"));
        self.fetch(url, check)
    }
}

#[cfg(test)]
pub(crate) mod tests;
