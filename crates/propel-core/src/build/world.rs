//! The base world cache: the world a bake generated (and, with `snapshot.warmup_join`, the
//! chunks one join loaded), kept as a tar under `worlds/sha256-<key>.tar` and staged into the next
//! image of the same server and world settings, so a plugin rebuild skips world generation and
//! its warmup join finds its chunks on disk.
//!
//! The key is everything that shapes a freshly generated world but the plugins, that is the point:
//! [`ResolvedRecipe::world_content`], which the seed comes from too, and `assets_hash`. So a world is
//! only cached and reused when no plugin can shape it before it exists: no recipe `world`, no mods, and
//! no plugin jar with `load: STARTUP` or a Paper `bootstrapper` ([`crate::jar::world_hook`]). A record
//! lists the [`Plugins`] that ran when it was generated, and is reused only by a recipe that still has
//! every one of them (by digest) and the same files for them: what a plugin left in the world on its
//! first enable is never carried into a build without it, or with other settings.
//! A pre-joined world is reused only with exactly its plugins: the join generated its chunks with
//! every plugin enabled, so one added since (a chunk populator) would have shaped them too.

use super::ImageOps;
use crate::digest::{Digest, Sha256Hex};
use crate::resolved::{ArtifactRole, ResolvedRecipe};
use crate::store::Store;
use crate::{PropelError, Result};
use propel_proto::plugins;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const SCHEMA: &str = "propel.world/v2";

/// `worlds/sha256-<key>.json`, written once its tar is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub schema: String,
    /// What the server ran when it generated the world.
    pub plugins: Plugins,
    /// The level directories the tar holds (`world`, and `world_nether` / `world_the_end` on a
    /// server that keeps dimensions apart).
    pub dirs: Vec<String>,
    pub sha256: Sha256Hex,
    pub bytes: u64,
    /// A warmup join loaded its chunks before it was saved.
    pub prejoined: bool,
}

/// What a server has in `plugins/`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugins {
    pub jars: BTreeSet<Sha256Hex>,
    /// All the rest by its path, their configuration above all.
    pub files: BTreeMap<String, Sha256Hex>,
}

/// The cache key of `r`'s base world.
pub fn key(r: &ResolvedRecipe, assets_hash: &Digest) -> Digest {
    let v = json!({
        "schema": SCHEMA,
        "world": r.world_content(),
        "assets_hash": assets_hash.to_string(),
    });
    crate::jcs::digest(&v).expect("resolved recipes contain only JCS-safe values")
}

/// The plugins of `r` when its world may be cached, else why not.
pub fn eligible(store: &Store, r: &ResolvedRecipe) -> std::result::Result<Plugins, String> {
    if !r.server.kind.paper_family() {
        return Err(format!("{} worlds aren't cached", r.server.kind.title()));
    }
    let mut plugins = Plugins::default();
    for a in &r.artifacts {
        match a.role {
            ArtifactRole::World => return Err("the recipe brings its own world".into()),
            ArtifactRole::Mod => return Err("a mod may shape the world".into()),
            _ if a.is_plugin_jar() => {}
            _ => {
                if a.dest.starts_with(plugins::DIR) {
                    plugins.files.insert(a.dest.clone(), a.sha256);
                }
                continue;
            }
        }
        if let Some(why) = crate::jar::world_hook(&store.blob(&a.sha256)) {
            return Err(format!("{} may shape the world: {why}", a.dest));
        }
        plugins.jars.insert(a.sha256);
    }
    Ok(plugins)
}

/// The level directories a server of `r` may write: `<level-name>` and Bukkit's separate
/// dimension directories.
pub fn level_dirs(r: &ResolvedRecipe) -> Vec<String> {
    let level = crate::recipe::level_name(&r.properties);
    vec![format!("{level}_nether"), format!("{level}_the_end"), level]
}

/// The cached world of `key`, when it is complete and `plugins` has every plugin it ran with (exactly
/// those, for a pre-joined one) and the same files.
pub fn usable(store: &Store, key: &Digest, plugins: &Plugins) -> Option<Record> {
    let rec: Record = serde_json::from_slice(&std::fs::read(store.world_meta(key)).ok()?).ok()?;
    let complete = rec.schema == SCHEMA
        && std::fs::metadata(store.world(key)).is_ok_and(|m| m.is_file() && m.len() == rec.bytes)
        && rec
            .dirs
            .iter()
            .all(|d| crate::jar::plain_rel_path(d) && !d.contains('/'));
    let plugins_fit = if rec.prejoined {
        rec.plugins == *plugins
    } else {
        rec.plugins.jars.is_subset(&plugins.jars) && rec.plugins.files == plugins.files
    };
    (complete && plugins_fit).then_some(rec)
}

/// Unpacks the cached world of `key` into the server dir `dir`, its sha256 checked first, and
/// returns its record; `Ok(None)` when no usable one is there (any more). Called under the world's
/// lock, so the record checked is the one in place now, not the one a plan read before another
/// build replaced it.
pub fn stage(store: &Store, key: &Digest, plugins: &Plugins, dir: &Path) -> Result<Option<Record>> {
    let Some(rec) = usable(store, key, plugins) else {
        return Ok(None);
    };
    let tar = store.world(key);
    let got = crate::assets::download::sha256_file(&tar).map_err(|e| PropelError::io("read", &tar, e))?;
    if got != rec.sha256 {
        let _ = crate::fsx::remove_any(&store.world_meta(key));
        return Err(PropelError::Internal(format!(
            "the cached world {} changed (sha256 {got}, recorded {}); build again to generate it anew",
            tar.display(),
            rec.sha256
        )));
    }
    crate::resolve::world::unpack(&tar, dir)?;
    Ok(Some(rec))
}

/// What a level directory holds that is no part of a base world: players' files (a warmup
/// join's are removed already) and the lock of the server that wrote it.
const NOT_WORLD: [&str; 6] = [
    "players",
    "playerdata",
    "stats",
    "advancements",
    "session.lock",
    "uid.dat",
];

/// Caches the world of the baked image `img`: its level directories copied out
/// ([`ImageOps::extract`]) under `scratch`, players' files dropped, packed and published with
/// its record. `Ok(None)`: the image holds no level directory.
#[allow(clippy::too_many_arguments)]
pub fn save(
    store: &Store,
    images: &dyn ImageOps,
    img: &Path,
    scratch: &Path,
    key: &Digest,
    r: &ResolvedRecipe,
    plugins: &Plugins,
    prejoined: bool,
) -> Result<Option<Record>> {
    let _guard = crate::fsx::RemoveOnDrop::new(scratch);
    let mut dirs = Vec::new();
    for d in level_dirs(r) {
        images.extract(img, &d, scratch)?;
        let root = scratch.join(&d);
        // The guest wrote the image: a level "directory" that is a symlink would point the
        // removals below at the host's own files. Never followed.
        match std::fs::symlink_metadata(&root) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(PropelError::Internal(format!(
                    "the image's {d} is a symlink; its world isn't cached"
                )));
            }
            Ok(m) if m.is_dir() => {}
            _ => continue,
        }
        for x in NOT_WORLD {
            crate::fsx::remove_any(&root.join(x))?;
        }
        dirs.push(d);
    }
    if dirs.is_empty() {
        return Ok(None);
    }
    dirs.sort();
    let worlds = store.worlds_dir();
    std::fs::create_dir_all(&worlds).map_err(|e| PropelError::io("create", &worlds, e))?;
    let tmp = store.world_tmp(&crate::store::op_id());
    let tmp_guard = crate::fsx::RemoveOnDrop::new(&tmp);
    {
        let f = std::fs::File::create(&tmp).map_err(|e| PropelError::io("write", &tmp, e))?;
        let mut w = std::io::BufWriter::new(f);
        crate::resolve::world::pack(scratch, &mut w)?;
        std::io::Write::flush(&mut w).map_err(|e| PropelError::io("write", &tmp, e))?;
    }
    let sha256 = crate::assets::download::sha256_file(&tmp).map_err(|e| PropelError::io("read", &tmp, e))?;
    let bytes = std::fs::metadata(&tmp)
        .map_err(|e| PropelError::io("stat", &tmp, e))?
        .len();
    crate::fsx::publish(&tmp, &store.world(key), 0o444)?;
    tmp_guard.disarm();
    let rec = Record {
        schema: SCHEMA.into(),
        plugins: plugins.clone(),
        dirs,
        sha256,
        bytes,
        prejoined,
    };
    crate::fsx::write_json(&store.world_meta(key), &rec, 0o444)?;
    Ok(Some(rec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::Recipe;
    use crate::resolved::{Resolution, ResolvedFile};

    struct Env {
        d: tempfile::TempDir,
        store: Store,
    }

    fn env() -> Env {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        Env { d, store }
    }

    impl Env {
        /// A plugin jar with `yml` as its `plugin.yml`, in the store.
        fn plugin(&self, name: &str, yml: &str) -> ResolvedFile {
            let p =
                crate::jar::tests::write_jar(self.d.path(), name, &[("plugin.yml", yml.as_bytes(), true)]);
            ResolvedFile {
                dest: format!("plugins/{name}"),
                sha256: self.store.put_blob_file(&p).unwrap().0,
            }
        }
    }

    fn jars<const N: usize>(jars: [Sha256Hex; N]) -> Plugins {
        Plugins {
            jars: jars.into(),
            files: BTreeMap::new(),
        }
    }

    const PAPER: &str = "[server]\ntype = \"paper@26.3\"\neula = true\n";

    fn resolved(text: &str, f: impl FnOnce(&mut Resolution)) -> ResolvedRecipe {
        let mut res = Resolution::paper(273, Sha256Hex([7; 32]));
        f(&mut res);
        ResolvedRecipe::new(&Recipe::from_toml(text, None).unwrap(), &res).unwrap()
    }

    #[test]
    fn the_key_is_what_shapes_a_world_and_never_a_plugin() {
        let e = env();
        let a = Digest([1; 32]);
        let base = key(&resolved(PAPER, |_| {}), &a);
        let p = e.plugin("p.jar", "name: P\n");
        assert_eq!(key(&resolved(PAPER, |r| r.plugins.push(p.clone())), &a), base);
        // Nor what a plugin finds beside it.
        let text = format!("{PAPER}[[files]]\nsrc = \"./c.yml\"\ndest = \"plugins/P/config.yml\"\n");
        let config = |r: &mut Resolution| {
            r.files.push(ResolvedFile {
                dest: "plugins/P/config.yml".into(),
                sha256: Sha256Hex([9; 32]),
            })
        };
        assert_eq!(key(&resolved(&text, config), &a), base);
        assert_ne!(key(&resolved(PAPER, |_| {}), &Digest([2; 32])), base);
        assert_ne!(key(&resolved(PAPER, |r| r.server.build = Some(274)), &a), base);
        let seeded = format!("{PAPER}[server.properties]\nlevel-seed = \"42\"\n");
        assert_ne!(key(&resolved(&seeded, |_| {}), &a), base);
        let motd = format!("{PAPER}[server.properties]\nmotd = \"hi\"\n");
        assert_ne!(key(&resolved(&motd, |_| {}), &a), base, "every property counts");
    }

    #[test]
    fn only_a_world_no_plugin_can_shape_is_cached() {
        let e = env();
        let p = e.plugin("p.jar", "name: P\nload: POSTWORLD\n");
        let r = resolved(PAPER, |r| r.plugins.push(p.clone()));
        assert_eq!(eligible(&e.store, &r).unwrap(), jars([p.sha256]));
        assert_eq!(
            eligible(&e.store, &resolved(PAPER, |_| {})).unwrap(),
            Plugins::default()
        );

        let s = e.plugin("s.jar", "name: S\nload: startup\n");
        let r = resolved(PAPER, |r| r.plugins.extend([p.clone(), s.clone()]));
        let why = eligible(&e.store, &r).unwrap_err();
        assert!(why.starts_with("plugins/s.jar may shape the world"), "{why}");

        // A jar a `[[files]]` entry drops into plugins/ counts as a plugin too.
        let text = format!("{PAPER}[[files]]\nsrc = \"./s.jar\"\ndest = \"plugins/s.jar\"\n");
        let r = resolved(&text, |r| r.files.push(s.clone()));
        assert!(eligible(&e.store, &r).is_err());
        // Any other file there is one for them.
        let text = format!("{PAPER}[[files]]\nsrc = \"./c.yml\"\ndest = \"plugins/S/config.yml\"\n");
        let r = resolved(&text, |r| {
            r.files.push(ResolvedFile {
                dest: "plugins/S/config.yml".into(),
                sha256: Sha256Hex([9; 32]),
            })
        });
        let config = BTreeMap::from([("plugins/S/config.yml".to_owned(), Sha256Hex([9; 32]))]);
        assert_eq!(
            eligible(&e.store, &r).unwrap(),
            Plugins {
                files: config,
                ..Default::default()
            }
        );

        let text = format!("{PAPER}[world]\npath = \"./w\"\n");
        let r = resolved(&text, |r| r.world = Some(Sha256Hex([5; 32])));
        assert_eq!(
            eligible(&e.store, &r).unwrap_err(),
            "the recipe brings its own world"
        );

        let mut r = resolved(PAPER, |_| {});
        r.artifacts.push(crate::resolved::Artifact {
            role: ArtifactRole::Mod,
            dest: "mods/m.jar".into(),
            sha256: Sha256Hex([6; 32]),
        });
        assert_eq!(eligible(&e.store, &r).unwrap_err(), "a mod may shape the world");

        let mut r = resolved(PAPER, |_| {});
        r.server.kind = crate::recipe::ServerType::Fabric;
        assert!(
            eligible(&e.store, &r)
                .unwrap_err()
                .contains("worlds aren't cached")
        );
    }

    #[test]
    fn level_dirs_follow_level_name() {
        let r = resolved(
            &format!("{PAPER}[server.properties]\nlevel-name = \"lobby\"\n"),
            |_| {},
        );
        assert_eq!(level_dirs(&r), ["lobby_nether", "lobby_the_end", "lobby"]);
    }

    /// An image whose `extract` copies from a directory.
    #[cfg(unix)]
    struct Dir(Option<std::path::PathBuf>);

    #[cfg(unix)]
    impl ImageOps for Dir {
        fn pack(&self, _: &Path, _: &Path, _: u64) -> Result<()> {
            unreachable!()
        }
        fn fsck(&self, _: &Path) -> Result<i32> {
            unreachable!()
        }
        fn shrink(&self, _: &Path, _: u64) -> Result<u64> {
            unreachable!()
        }
        fn extract(&self, _: &Path, dir: &str, out: &Path) -> Result<()> {
            if let Some(src) = self.0.as_ref().map(|s| s.join(dir)).filter(|s| s.is_dir()) {
                std::fs::create_dir_all(out).unwrap();
                let st = std::process::Command::new("cp")
                    .arg("-r")
                    .arg(&src)
                    .arg(out.join(dir))
                    .status()
                    .unwrap();
                assert!(st.success());
            }
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_world_is_usable_by_a_superset_of_its_plugins_and_checked_when_staged() {
        let e = env();
        let r = resolved(PAPER, |_| {});
        let k = key(&r, &Digest([1; 32]));
        let scratch = e.d.path().join("scratch");
        // No level directory: nothing saved.
        let none = save(
            &e.store,
            &Dir(None),
            Path::new("img"),
            &scratch,
            &k,
            &r,
            &Plugins::default(),
            false,
        );
        assert_eq!(none.unwrap(), None);
        assert!(!scratch.exists() && usable(&e.store, &k, &Plugins::default()).is_none());

        let src = e.d.path().join("img");
        for f in [
            "world/level.dat",
            "world/playerdata/p.dat",
            "world/uid.dat",
            "world_nether/level.dat",
        ] {
            let p = src.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, f).unwrap();
        }
        let plugins = jars([Sha256Hex([3; 32])]);
        let rec = save(
            &e.store,
            &Dir(Some(src)),
            Path::new("img"),
            &scratch,
            &k,
            &r,
            &plugins,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(rec.dirs, ["world", "world_nether"]);
        assert!(rec.prejoined && !scratch.exists());

        assert!(
            usable(&e.store, &k, &Plugins::default()).is_none(),
            "it ran with a plugin"
        );
        // Pre-joined: its chunks were generated with exactly these plugins.
        let more = jars([Sha256Hex([3; 32]), Sha256Hex([4; 32])]);
        assert_eq!(
            usable(&e.store, &k, &more),
            None,
            "a plugin was added since the join"
        );
        assert_eq!(usable(&e.store, &k, &plugins), Some(rec.clone()));
        assert_eq!(stage(&e.store, &k, &more, &e.d.path().join("no")).unwrap(), None);
        assert!(!e.d.path().join("no").exists());
        // Not pre-joined: any superset of its plugins.
        let unjoined = Record {
            prejoined: false,
            ..rec.clone()
        };
        std::fs::remove_file(e.store.world_meta(&k)).unwrap();
        crate::fsx::write_json(&e.store.world_meta(&k), &unjoined, 0o644).unwrap();
        assert_eq!(usable(&e.store, &k, &more), Some(unjoined));
        // But with its files as they were.
        let mut set_up = more.clone();
        set_up
            .files
            .insert("plugins/A/config.yml".into(), Sha256Hex([5; 32]));
        assert_eq!(usable(&e.store, &k, &set_up), None);
        std::fs::remove_file(e.store.world_meta(&k)).unwrap();
        crate::fsx::write_json(&e.store.world_meta(&k), &rec, 0o644).unwrap();

        let out = e.d.path().join("server");
        assert_eq!(stage(&e.store, &k, &plugins, &out).unwrap(), Some(rec.clone()));
        assert!(out.join("world/level.dat").is_file() && out.join("world_nether/level.dat").is_file());
        assert!(!out.join("world/playerdata").exists() && !out.join("world/uid.dat").exists());

        // A record naming a dir that isn't one plain name is never used.
        let mut bad = rec.clone();
        bad.dirs = vec!["../x".into()];
        std::fs::remove_file(e.store.world_meta(&k)).unwrap();
        crate::fsx::write_json(&e.store.world_meta(&k), &bad, 0o644).unwrap();
        assert!(usable(&e.store, &k, &plugins).is_none());
        std::fs::remove_file(e.store.world_meta(&k)).unwrap();
        crate::fsx::write_json(&e.store.world_meta(&k), &rec, 0o644).unwrap();

        // A tar that changed since: refused, its record dropped.
        let tar = e.store.world(&k);
        crate::fsx::chmod(&tar, 0o644).unwrap();
        std::fs::write(&tar, vec![0u8; rec.bytes as usize]).unwrap();
        let err = stage(&e.store, &k, &plugins, &e.d.path().join("again"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed"), "{err}");
        assert!(!e.store.world_meta(&k).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_level_dir_the_guest_made_a_symlink_is_never_followed() {
        let e = env();
        let r = resolved(PAPER, |_| {});
        let k = key(&r, &Digest([1; 32]));
        // What the removals would reach through `world -> victim`.
        let victim = e.d.path().join("victim");
        std::fs::create_dir_all(victim.join("playerdata")).unwrap();
        std::fs::write(victim.join("uid.dat"), "host").unwrap();
        let src = e.d.path().join("img");
        std::fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink(&victim, src.join("world")).unwrap();

        /// `extract` as `debugfs rdump` does it: a symlink comes out as a symlink.
        struct Links(std::path::PathBuf);
        impl ImageOps for Links {
            fn pack(&self, _: &Path, _: &Path, _: u64) -> Result<()> {
                unreachable!()
            }
            fn fsck(&self, _: &Path) -> Result<i32> {
                unreachable!()
            }
            fn shrink(&self, _: &Path, _: u64) -> Result<u64> {
                unreachable!()
            }
            fn extract(&self, _: &Path, dir: &str, out: &Path) -> Result<()> {
                let src = self.0.join(dir);
                if let Ok(target) = std::fs::read_link(&src) {
                    std::fs::create_dir_all(out).unwrap();
                    std::os::unix::fs::symlink(target, out.join(dir)).unwrap();
                }
                Ok(())
            }
        }
        let scratch = e.d.path().join("scratch");
        let err = save(
            &e.store,
            &Links(src),
            Path::new("img"),
            &scratch,
            &k,
            &r,
            &Plugins::default(),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("world is a symlink"), "{err}");
        assert!(victim.join("playerdata").is_dir() && victim.join("uid.dat").is_file());
        assert!(!scratch.exists() && usable(&e.store, &k, &Plugins::default()).is_none());
    }
}
