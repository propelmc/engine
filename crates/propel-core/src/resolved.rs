//! The resolved recipe and its `recipe_hash` (spec §5.3).
//!
//! Resolution (Fill v3, Modrinth, blob uploads) produces a [`Resolution`]: the concrete
//! build number and the sha256 of every input. [`ResolvedRecipe::new`] combines it with the
//! [`Recipe`] into a fully explicit, default-applied description of the server, and
//! `recipe_hash = sha256(JCS(resolved recipe))`.
//!
//! What is *not* hashed: the recipe `name` (a label — renaming must not invalidate a snapshot),
//! TOML formatting/key order, the declaration order of plugins/files (artifacts are sorted by
//! destination, which also makes duplicate destinations an error), and how a destination is
//! spelled (`./a` and `a` are the same file).

use crate::assets::rootfs;
use crate::digest::{Digest, Sha256Hex};
use crate::recipe::{
    Build, Egress, PropertyValue, ReadyCondition, Recipe, ServerType, Vm, level_name, normalize_dest,
};
use crate::velocity;
use crate::{PropelError, Result};
use propel_proto::api::BackendId;
use propel_proto::guest::{GuestServer, LaunchConfig, LaunchEgress, LaunchNetwork, LaunchVm};
use propel_proto::plugins;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

pub const RESOLVED_SCHEMA: u32 = 1;

/// The most CPUs Firecracker gives a VM.
const FIRECRACKER_VCPUS: u32 = 32;

/// `server.properties` Propel sets unless the recipe overrides them (Paper 26.3 ships
/// `white-list=true`).
pub fn default_properties() -> BTreeMap<String, PropertyValue> {
    [
        ("online-mode", false),
        ("white-list", false),
        ("enable-rcon", false),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), PropertyValue::Bool(v)))
    .collect()
}

/// Bukkit's config file in the server dir.
pub const BUKKIT_YML: &str = "bukkit.yml";

/// The `bukkit.yml` Propel writes unless the recipe brings its own (`[[files]]` with
/// `dest = "bukkit.yml"`): every player reaches the guest from the one forwarder address, so
/// Bukkit's per-IP `connection-throttle` (4 s by default) would kick a second player who joins —
/// or a zero-kick `reset`'s reconnects — with "Connection throttled". Paper fills in every key
/// this leaves out and writes the whole file back on its first start (the bake).
pub const DEFAULT_BUKKIT_YML: &str = "# Written by Propel: every connection arrives from its forwarder's one address,\n\
# so the per-IP connection throttle is off. Bring your own bukkit.yml through [[files]] to\n\
# change it.\n\
settings:\n  connection-throttle: -1\n";

/// Every file Propel writes with a default the recipe may replace: server-dir path → content.
/// Only the Paper family reads `bukkit.yml`.
pub const DEFAULT_FILES: &[(&str, &str)] = &[(BUKKIT_YML, DEFAULT_BUKKIT_YML)];

/// Velocity's config file, written by Propel ([`velocity::render`]).
pub const VELOCITY_TOML: &str = "velocity.toml";
/// The file Velocity reads its modern-forwarding secret from (`forwarding-secret-file`).
pub const FORWARDING_SECRET: &str = "forwarding.secret";

/// The [`DEFAULT_FILES`] `kind` reads that no artifact replaces.
fn default_files_for(kind: &ServerType, artifacts: &[Artifact]) -> BTreeMap<&'static str, &'static str> {
    DEFAULT_FILES
        .iter()
        .filter(|_| kind.paper_family())
        .filter(|(d, _)| !artifacts.iter().any(|a| a.dest == *d))
        .copied()
        .collect()
}

/// Concrete inputs found by resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The server as resolved: its build, the jar's sha256 and, for Fabric, what the launcher
    /// installs.
    pub server: ResolvedServer,
    /// Files placed before the first start so the bake needs no network: the vanilla jar a
    /// Paperclip patches (`cache/mojang_<version>.jar`), a custom server's `seed_files`.
    pub seeds: Vec<ResolvedFile>,
    /// Every plugin jar (a `path` directory contributes one entry per jar).
    pub plugins: Vec<ResolvedFile>,
    /// Every Fabric mod jar, under `mods/`.
    pub mods: Vec<ResolvedFile>,
    /// Velocity's `forwarding_secret_file`, installed as [`FORWARDING_SECRET`].
    pub secret: Option<Sha256Hex>,
    /// One digest per recipe `[[files]]` entry, keyed by its (normalized) `dest`.
    pub files: Vec<ResolvedFile>,
    /// Digest of the deterministic world tar, when the recipe has `[world]`.
    pub world: Option<Sha256Hex>,
}

#[cfg(test)]
impl Resolution {
    /// Paper 26.3 `build` with jar `sha256` and nothing else.
    pub(crate) fn paper(build: u32, sha256: Sha256Hex) -> Self {
        Resolution {
            server: ResolvedServer {
                kind: ServerType::Paper,
                version: "26.3".into(),
                build: Some(build),
                sha256,
                loader: None,
                installer: None,
                vanilla: None,
                libraries: Vec::new(),
            },
            seeds: Vec::new(),
            plugins: Vec::new(),
            mods: Vec::new(),
            secret: None,
            files: Vec::new(),
            world: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFile {
    /// Path inside the server dir, e.g. `plugins/LuckPerms-Bukkit-5.5.71.jar`.
    pub dest: String,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactRole {
    ServerJar,
    Plugin,
    File,
    World,
    Seed,
    Mod,
    Secret,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub role: ArtifactRole,
    pub dest: String,
    pub sha256: Sha256Hex,
}

impl Artifact {
    /// Whether the server loads it as a plugin: one of the recipe's, or a jar that `[[files]]` or
    /// `seed_files` place in `plugins/`.
    pub fn is_plugin_jar(&self) -> bool {
        self.role == ArtifactRole::Plugin || plugins::is_jar(&self.dest)
    }
}

/// The resolved server. A Paper server's JSON shape is unchanged from v0.1; the fields a type
/// has no use for are absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedServer {
    #[serde(rename = "type")]
    pub kind: ServerType,
    /// Empty for a custom jar.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// The project's build number (Paper, Folia, Purpur, Velocity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<u32>,
    /// The sha256 of the jar the guest runs (Fabric: the server launcher).
    pub sha256: Sha256Hex,
    /// Fabric's loader version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// Fabric's installer (launcher) version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer: Option<String>,
    /// The vanilla server jar's sha256: seeded into a Paperclip's cache, verified after a Fabric
    /// launcher's bake downloaded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vanilla: Option<Sha256Hex>,
    /// The Maven libraries a Fabric launcher downloads, verified after the bake.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libraries: Vec<Library>,
}

/// What a server image holds of its server's first start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    /// A bake boot started the server once (and stopped it): its world and first-start files.
    Baked,
    /// Never started: the snapshot boot is the server's first start (a single-boot build).
    FirstStart,
}

/// One Maven library by its coordinates (`net.fabricmc:fabric-loader:0.20.1`) and sha256.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Library {
    pub name: String,
    pub sha256: Sha256Hex,
}

impl Library {
    /// Its path under a Maven repository (and Fabric's `libraries/`):
    /// `net/fabricmc/fabric-loader/0.20.1/fabric-loader-0.20.1.jar`. `None` for coordinates
    /// that are not `group:artifact:version[:classifier]` of plain segments.
    pub fn maven_path(&self) -> Option<String> {
        maven_path(&self.name)
    }
}

/// See [`Library::maven_path`].
pub fn maven_path(coords: &str) -> Option<String> {
    let parts: Vec<&str> = coords.split(':').collect();
    let plain = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
    };
    if !(3..=4).contains(&parts.len()) || !parts.iter().all(|p| plain(p)) {
        return None;
    }
    let (group, artifact, version) = (parts[0], parts[1], parts[2]);
    let classifier = parts.get(3).map(|c| format!("-{c}")).unwrap_or_default();
    Some(format!(
        "{}/{artifact}/{version}/{artifact}-{version}{classifier}.jar",
        group.replace('.', "/")
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedJava {
    pub heap_mib: u32,
    /// The complete JVM argument list (Propel's fixed flags, then the recipe's `java.args`).
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedNetwork {
    pub ports: Vec<u16>,
    pub egress: Egress,
    /// Empty unless `egress = "nat"` (DNS is ignored offline, so it must not affect the hash).
    pub dns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedWarmup {
    pub line: String,
    pub expect: Option<String>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedSnapshot {
    pub ready: ReadyCondition,
    pub warmup: Vec<ResolvedWarmup>,
    pub settle_ms: u64,
    pub prep: bool,
    pub max_age_s: u64,
    pub debug_exec: bool,
    /// [`Recipe::warmup_join`] (default applied). Absent when off, so a recipe without the join
    /// hashes as it did before the field existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warmup_join: bool,
    /// The recipe says `warmup_join = true` itself: a build whose join fails then fails too. Written nowhere, as
    /// it is no other server: the hash stays what it is, and a snapshot's manifest says it
    /// ([`propel_proto::api::WarmupJoin`]).
    #[serde(skip)]
    pub warmup_join_required: bool,
    /// `snapshot.bake`, where leaving it out is an answer of its own. Absent then, as above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bake: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedRecipe {
    pub recipe_schema: u32,
    pub server: ResolvedServer,
    /// Sorted by `dest`.
    pub artifacts: Vec<Artifact>,
    pub properties: BTreeMap<String, PropertyValue>,
    /// The sha256 of each [`ResolvedRecipe::default_files`] entry the image gets. Snapshots are
    /// found by `recipe_hash`, so a Propel whose defaults differ never reuses one baked with
    /// another's. Absent when there are none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub defaults: BTreeMap<String, Sha256Hex>,
    /// Velocity's whole `velocity.toml`, Propel's defaults with `[server.velocity]` merged over
    /// them (as JSON). Absent for a Minecraft server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub velocity: Option<Value>,
    pub vm: Vm,
    pub java: ResolvedJava,
    pub network: ResolvedNetwork,
    pub snapshot: ResolvedSnapshot,
}

/// Propel's fixed JVM flags for a `server` on `backend`, in a VM with `memory_mib` of memory and `vcpus` CPUs,
/// followed by the recipe's (spec §4.2). Everywhere the JVM stays in the pages it has: each one that it touches
/// after its snapshot is the server's own from then on. On macOS, where a server only costs the memory it uses,
/// in pages of 16 KiB, it also starts with a small heap and gives back what it no longer needs; so it does
/// everywhere in a small VM ([`recipe::is_small`](crate::recipe::is_small)). (Else, with 2 MiB pages or behind gVisor, that saves nothing: a
/// heap of one size is quicker there. A Firecracker snapshot runs on any backing, so it has that heap on
/// `file-4k` too.)
pub fn jvm_args(
    server: GuestServer,
    backend: BackendId,
    memory_mib: u32,
    vcpus: u32,
    heap_mib: u32,
    extra: &[String],
) -> Vec<String> {
    let mib = |mib| crate::recipe::MemSize { mib };
    let heap = mib(heap_mib);
    let small = crate::recipe::is_small(server, memory_mib);
    let lean = backend == BackendId::Hvf || small;
    let start = if lean { mib(heap_mib.min(192)) } else { heap };
    let mut args = vec![
        format!("-Xms{start}"),
        format!("-Xmx{heap}"),
        "-XX:+UseG1GC".to_owned(),
        format!("-javaagent:/{}", rootfs::AGENT_PATH),
        format!(
            "-javaagent:/{}={}",
            rootfs::RENEW_PATH,
            propel_proto::guest::RENEW_SOCKET
        ),
    ];
    if server.loads_plugins_late() {
        args.push(format!(
            "-javaagent:/{}={}",
            rootfs::LOAD_PATH,
            propel_proto::guest::LOAD_SOCKET
        ));
    }
    args.extend([
        "-Dsun.net.inetaddr.ttl=0".to_owned(),
        format!("-Djava.security.properties=/{}", rootfs::JAVA_SECURITY_PATH),
        // Paper starts a chunk worker for every fourth CPU, which is one in most VMs. With 4 CPUs, 3 make new
        // chunks 1.6 times as fast; with 6, 5 are another 12 % faster.
        format!("-DPaper.WorkerThreadCount={}", vcpus.saturating_sub(1).max(3)),
    ]);
    // The JVM takes 2 compiler threads up to 3 CPUs and a third with 4. Snapshots built with that one tick 0.8 ms
    // slower with 320 cows (measured on an M3 Pro, 10 to 14 snapshots each), and are built no sooner. With more
    // CPUs it wasn't measured. Said for fewer too, so that the image is the same with 2 CPUs and with 4.
    if vcpus <= 4 {
        args.push("-XX:CICompilerCount=2".to_owned());
    }
    if lean {
        args.extend(
            [
                "-XX:MinHeapFreeRatio=20",
                "-XX:MaxHeapFreeRatio=40",
                // Memory that was freed goes back, the compiler's above all.
                "-XX:+UnlockExperimentalVMOptions",
                "-XX:TrimNativeHeapInterval=3000",
            ]
            .map(str::to_owned),
        );
    }
    if small {
        // Its objects take a tenth less room. The first start of a Paper 1.21, which rewrites its own jar for old
        // plugins while it makes its world, needs more than 448 MiB of heap without this.
        args.push("-XX:+UseCompactObjectHeaders".to_owned());
    }
    // A marking walks the whole heap, and what follows moves much of it. Only once it is nearly full, not
    // when G1 guesses that it might be.
    args.push("-XX:-G1UseAdaptiveIHOP".to_owned());
    args.push("-XX:InitiatingHeapOccupancyPercent=85".to_owned());
    // New objects take turns in a small part of the heap, not in all that is free: an idle server would go
    // through all of that within half an hour.
    args.push(format!(
        "-XX:MaxNewSize={}",
        mib((heap_mib / 8).max(128).min(heap_mib))
    ));
    args.extend(extra.iter().cloned());
    args
}

/// The first way two artifacts' destinations overlap — one inside the other (a file `plugins`
/// next to `plugins/x.jar`, a `[[files]]` entry inside the world) — or one lands on a path
/// Propel writes itself. Each input owns its whole destination, so nothing writes through
/// another's.
pub fn dest_conflict(artifacts: &[Artifact]) -> Option<String> {
    let by_dest: BTreeMap<&str, ArtifactRole> = artifacts.iter().map(|a| (a.dest.as_str(), a.role)).collect();
    for a in artifacts {
        // Propel installs the forwarding secret itself, from this artifact; nothing else lands there.
        let own = a.role == ArtifactRole::Secret && a.dest == FORWARDING_SECRET;
        if !own && crate::recipe::written_by_propel(&a.dest) {
            return Some(format!("{:?} ({:?}) is written by Propel", a.dest, a.role));
        }
        // A default file can be replaced, never turned into a directory.
        if let Some(d) = DEFAULT_FILES
            .iter()
            .find(|(d, _)| a.dest.strip_prefix(d).is_some_and(|rest| rest.starts_with('/')))
        {
            return Some(format!(
                "{:?} ({:?}) is inside {:?}, a file Propel writes unless an input replaces it",
                a.dest, a.role, d.0
            ));
        }
        let mut parent = Path::new(&a.dest).parent();
        while let Some(p) = parent.filter(|p| !p.as_os_str().is_empty()) {
            if let Some(role) = p.to_str().and_then(|p| by_dest.get(p)) {
                return Some(format!(
                    "{:?} ({:?}) is inside {:?} ({role:?}); one input cannot write into another",
                    a.dest,
                    a.role,
                    p.display().to_string()
                ));
            }
            parent = p.parent();
        }
    }
    None
}

impl ResolvedRecipe {
    /// The bake input, so the EULA must be accepted (`validate_for_build`). Everything in the
    /// result is JCS-safe, which makes [`Self::recipe_hash`] infallible.
    #[cfg(test)]
    pub fn new(recipe: &Recipe, res: &Resolution) -> Result<Self> {
        ResolvedRecipe::new_on(BackendId::Firecracker, recipe, res)
    }

    /// `recipe` with everything it names resolved, for a server on `backend`.
    pub fn new_on(backend: BackendId, recipe: &Recipe, res: &Resolution) -> Result<Self> {
        recipe.validate_for_build(None)?;
        let invalid = |msg: String| PropelError::recipe_invalid(None, msg);
        let too_large = match backend {
            BackendId::Hvf => crate::macos::too_large(recipe.vm.memory_mib),
            BackendId::Firecracker => (recipe.vm.vcpus > FIRECRACKER_VCPUS).then(|| {
                format!(
                    "vm.vcpus: a server on Firecracker has up to {FIRECRACKER_VCPUS} CPUs, not {}",
                    recipe.vm.vcpus
                )
            }),
            BackendId::Gvisor => None,
        };
        if let Some(e) = too_large {
            return Err(invalid(e));
        }
        let rs = &res.server;
        if rs.kind != recipe.server.kind || rs.version != recipe.server.version().unwrap_or_default() {
            return Err(PropelError::internal(format!(
                "resolution is for {}@{}, the recipe for {}",
                rs.kind,
                rs.version,
                recipe.server.type_spec()
            )));
        }
        match recipe.server.build() {
            Some(Build::Number(n)) if rs.build != Some(*n) => {
                return Err(invalid(format!(
                    "server.type: recipe pins build {n}, resolution found {:?}",
                    rs.build
                )));
            }
            Some(Build::Loader(l)) if rs.loader.as_deref() != Some(l) => {
                return Err(invalid(format!(
                    "server.type: recipe pins loader {l}, resolution found {:?}",
                    rs.loader
                )));
            }
            _ => {}
        }
        if let Some(pinned) = recipe.server.sha256
            && pinned != rs.sha256
        {
            return Err(invalid(format!(
                "server.sha256: recipe pins {pinned}, download is {}",
                rs.sha256
            )));
        }
        if res.secret.is_some() != recipe.server.forwarding_secret_file.is_some() {
            return Err(PropelError::internal(
                "resolution forwarding secret does not match the recipe",
            ));
        }
        let mut file_digests: BTreeMap<&str, Sha256Hex> =
            res.files.iter().map(|f| (f.dest.as_str(), f.sha256)).collect();
        if file_digests.len() != res.files.len() || file_digests.len() != recipe.files.len() {
            return Err(PropelError::internal(format!(
                "resolution has {} file digests for {} [[files]] entries",
                res.files.len(),
                recipe.files.len()
            )));
        }
        if res.world.is_some() != recipe.world.is_some() {
            return Err(PropelError::internal(
                "resolution world digest does not match recipe [world]",
            ));
        }

        let kind = &recipe.server.kind;
        let mut properties = BTreeMap::new();
        if !kind.is_proxy() {
            properties = default_properties();
            properties.extend(recipe.server.properties.clone());
        }

        let mut artifacts = vec![Artifact {
            role: ArtifactRole::ServerJar,
            dest: propel_proto::guest::SERVER_JAR.into(),
            sha256: rs.sha256,
        }];
        for (role, dir, list) in [
            (ArtifactRole::Plugin, propel_proto::plugins::DIR, &res.plugins),
            (ArtifactRole::Mod, "mods/", &res.mods),
        ] {
            for p in list {
                let file = p.dest.strip_prefix(dir);
                if file.is_none_or(|f| f.is_empty() || f.contains('/')) {
                    return Err(PropelError::internal(format!(
                        "{role:?} dest {:?} must be {dir}<file>",
                        p.dest
                    )));
                }
                artifacts.push(Artifact {
                    role,
                    dest: p.dest.clone(),
                    sha256: p.sha256,
                });
            }
        }
        for s in &res.seeds {
            artifacts.push(Artifact {
                role: ArtifactRole::Seed,
                dest: s.dest.clone(),
                sha256: s.sha256,
            });
        }
        if let Some(sha256) = res.secret {
            artifacts.push(Artifact {
                role: ArtifactRole::Secret,
                dest: FORWARDING_SECRET.into(),
                sha256,
            });
        }
        for f in &recipe.files {
            let dest = normalize_dest(&f.dest).expect("validated");
            let sha256 = file_digests.remove(dest.as_str()).ok_or_else(|| {
                PropelError::internal(format!("resolution has no digest for [[files]] dest {dest:?}"))
            })?;
            artifacts.push(Artifact {
                role: ArtifactRole::File,
                dest,
                sha256,
            });
        }
        if let Some(sha) = res.world {
            artifacts.push(Artifact {
                role: ArtifactRole::World,
                dest: level_name(&properties),
                sha256: sha,
            });
        }
        if let Some(a) = artifacts
            .iter()
            .find(|a| normalize_dest(&a.dest).as_deref() != Some(a.dest.as_str()))
        {
            return Err(PropelError::internal(format!(
                "artifact dest {:?} is not a canonical path inside the server dir",
                a.dest
            )));
        }
        artifacts.sort_by(|a, b| a.dest.cmp(&b.dest).then(a.role.cmp(&b.role)));
        if let Some(w) = artifacts.windows(2).find(|w| w[0].dest == w[1].dest) {
            return Err(invalid(format!(
                "two inputs write {:?} ({:?} and {:?})",
                w[0].dest, w[0].role, w[1].role
            )));
        }
        if let Some(problem) = dest_conflict(&artifacts) {
            return Err(invalid(problem));
        }

        let heap_mib = recipe.heap_mib();
        let snap = &recipe.snapshot;
        let velocity = if kind.is_proxy() {
            Some(velocity::config(recipe.online_mode(), &recipe.server.velocity))
        } else {
            None
        };
        let mut defaults: BTreeMap<String, Sha256Hex> = default_files_for(kind, &artifacts)
            .into_iter()
            .map(|(d, body)| (d.to_owned(), Sha256Hex::of(body.as_bytes())))
            .collect();
        if let Some(v) = &velocity {
            defaults.insert(
                VELOCITY_TOML.into(),
                Sha256Hex::of(velocity::render(v).as_bytes()),
            );
        }
        let resolved = ResolvedRecipe {
            recipe_schema: RESOLVED_SCHEMA,
            server: rs.clone(),
            defaults,
            velocity,
            artifacts,
            properties,
            vm: recipe.vm.clone(),
            java: ResolvedJava {
                heap_mib,
                args: jvm_args(
                    kind.guest(),
                    backend,
                    recipe.vm.memory_mib,
                    recipe.vm.vcpus,
                    heap_mib,
                    &recipe.java.args,
                ),
            },
            network: ResolvedNetwork {
                ports: recipe.network.ports.clone(),
                egress: recipe.network.egress.clone(),
                dns: match recipe.network.egress {
                    Egress::Nat if recipe.network.dns.is_empty() => propel_proto::guest::DEFAULT_NAT_DNS
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    Egress::Nat => recipe.network.dns.clone(),
                    _ => Vec::new(),
                },
            },
            snapshot: ResolvedSnapshot {
                ready: snap.ready.clone(),
                warmup: snap
                    .warmup
                    .iter()
                    .map(|w| ResolvedWarmup {
                        line: w.line.clone(),
                        expect: w.expect.clone(),
                        timeout_ms: w.timeout.as_millis(),
                    })
                    .collect(),
                settle_ms: recipe.settle().as_millis(),
                prep: snap.prep,
                max_age_s: snap.max_age.as_secs(),
                debug_exec: snap.debug_exec,
                warmup_join: recipe.warmup_join(),
                warmup_join_required: recipe.warmup_join() && snap.warmup_join == Some(true),
                bake: snap.bake,
            },
        };
        crate::jcs::canonical_bytes(&resolved).map_err(|e| invalid(e.to_string()))?;
        Ok(resolved)
    }

    /// `sha256(JCS(self))`.
    pub fn recipe_hash(&self) -> Digest {
        crate::jcs::digest(self).expect("resolved recipes contain only JCS-safe values")
    }

    /// The RFC 8785 canonical JSON, as written to `recipes/<recipe_hash>/recipe.json`.
    pub fn canonical_json(&self) -> Vec<u8> {
        crate::jcs::canonical_bytes(self).expect("resolved recipes contain only JCS-safe values")
    }

    /// `.propel/launch.json` of the baked server image: the JVM arguments, the guest network,
    /// the tmpfs sizes and `debug_exec`.
    pub fn launch_config(&self) -> LaunchConfig {
        let mut launch = LaunchConfig::new(self.java.args.clone());
        launch.server = self.server.kind.guest();
        // Velocity refuses Minecraft's `--nogui` (`nogui is not a recognized option`).
        launch.java.server_args = launch.server.server_args();
        launch.network = LaunchNetwork {
            egress: match self.network.egress {
                Egress::Nat => LaunchEgress::Nat,
                _ => LaunchEgress::None,
            },
            bake: if self.bake_offline() {
                LaunchEgress::None
            } else {
                LaunchEgress::Nat
            },
            dns: self
                .network
                .dns
                .iter()
                .map(|d| d.parse().expect("validated: IPv4 nameservers"))
                .collect(),
        };
        launch.vm = LaunchVm {
            run_mib: self.vm.run_mib,
            tmp_mib: self.vm.tmp_mib,
        };
        launch.debug_exec = self.snapshot.debug_exec;
        launch
    }

    /// Whether a plugin may want egress on its first start: many fetch their own libraries there
    /// (LuckPerms downloads its storage drivers and disables itself without them). Not where the
    /// recipe says otherwise (`snapshot.bake = false`).
    pub fn plugins_want_egress(&self) -> bool {
        self.snapshot.bake != Some(false) && self.artifacts.iter().any(Artifact::is_plugin_jar)
    }

    /// Whether a bake is the only start that has a network for a plugin's first one: the snapshot's VM has what
    /// the recipe gives, and without a bake that has to do.
    pub fn only_a_bake_is_online(&self) -> bool {
        self.snapshot.bake != Some(false) && self.network.egress != Egress::Nat
    }

    /// Whether the bake runs offline: everything the server's first start needs is in the
    /// image. A Paperclip (managed, or custom with `seed_files`) finds its vanilla jar seeded;
    /// Velocity and a vanilla jar download nothing; Fabric's launcher downloads the game and its
    /// libraries (verified after the bake), and an unseeded custom Paper jar may patch. Plugins
    /// keep the bake online ([`ResolvedRecipe::plugins_want_egress`]).
    pub fn bake_offline(&self) -> bool {
        if self.plugins_want_egress() {
            return false;
        }
        match &self.server.kind {
            ServerType::Fabric => false,
            ServerType::Velocity | ServerType::Vanilla => true,
            k if k.paper_family() => self.artifacts.iter().any(|a| a.role == ArtifactRole::Seed),
            _ => false,
        }
    }

    /// The files Propel writes that the recipe may replace or configure (server-dir path →
    /// content): the [`DEFAULT_FILES`] its server reads and no input lands on
    /// ([`DEFAULT_BUKKIT_YML`] unless one is `bukkit.yml`), and Velocity's `velocity.toml`.
    pub fn default_files(&self) -> BTreeMap<&'static str, String> {
        let mut files: BTreeMap<&'static str, String> = default_files_for(&self.server.kind, &self.artifacts)
            .into_iter()
            .map(|(d, b)| (d, b.to_owned()))
            .collect();
        if let Some(v) = &self.velocity {
            files.insert(VELOCITY_TOML, velocity::render(v));
        }
        files
    }

    /// The part of the resolved recipe that ends up inside the baked server image: every input
    /// file, the server properties, the [`Self::default_files`], and everything
    /// [`Self::launch_config`] writes. The VM shape
    /// (`memory_mib`, `vcpus` — except through the JVM arguments they set: the default heap, the
    /// chunk workers), the extra ports and the snapshot steps are not in it: changing them
    /// re-snapshots but never re-bakes.
    pub fn server_content(&self) -> Value {
        self.server_content_with(&self.launch_config(), ImageKind::Baked)
    }

    /// [`Self::server_content`] of an image that starts with `launch` (a direct launch's, which
    /// the build derives from the patched Paperclip) and is of `kind`: an unbaked image (the
    /// snapshot boot is its server's first start) is another image than the baked one.
    pub fn server_content_with(&self, launch: &LaunchConfig, kind: ImageKind) -> Value {
        let mut v = json!({
            "recipe_schema": self.recipe_schema,
            "server": self.server,
            "artifacts": self.artifacts,
            "properties": self.properties,
            "defaults": self.default_files(),
            "launch": launch,
        });
        if kind == ImageKind::FirstStart {
            v["image"] = json!("first_start");
        }
        v
    }

    /// The bake cache key (spec §5.3): `sha256(JCS(server content) ‖ assets_hash)`, where
    /// `assets_hash` contributes its 32 raw bytes. It names `images/sha256-<hex>.ext4`: the same
    /// inputs on the same runtime assets always reuse one baked image.
    pub fn bake_key(&self, assets_hash: &Digest) -> Digest {
        self.bake_key_with(assets_hash, &self.launch_config(), ImageKind::Baked)
    }

    /// The server that is left of it without its plugins: nothing is in `plugins/`, no jar and no file.
    pub fn without_plugins(&self) -> ResolvedRecipe {
        let mut r = self.clone();
        r.artifacts.retain(|a| !a.dest.starts_with(plugins::DIR));
        r
    }

    /// What decides the world this server generates, as far as the recipe does and unless a plugin has
    /// a hand in it: the server [without its plugins](Self::without_plugins), its properties and its
    /// files. The seed that an image pins and the key of a cached world both come from this, so a recipe
    /// has one world whichever plugins it lists.
    pub fn world_content(&self) -> Value {
        let r = self.without_plugins();
        json!({
            "server": r.server,
            "properties": r.properties,
            "artifacts": r.artifacts,
            "defaults": r.default_files(),
        })
    }

    /// The bake key of an image that starts with `launch` and is of `kind`.
    pub fn bake_key_with(&self, assets_hash: &Digest, launch: &LaunchConfig, kind: ImageKind) -> Digest {
        let mut bytes = crate::jcs::canonical_bytes(&self.server_content_with(launch, kind))
            .expect("resolved recipes contain only JCS-safe values");
        bytes.extend_from_slice(&assets_hash.0);
        Digest::of(&bytes)
    }
}

#[cfg(test)]
pub(crate) mod tests;
