//! What Propel keeps in its directories, by name: what goes when it is to go, and nothing else. A home or a
//! run directory may be any the user names (`PROPEL_HOME`, `PROPEL_RUN_DIR`), with a `worlds`, an `images`
//! or a `run` of their own in it.

use super::{IMAGE_TMP_PREFIX, OP_ID_PREFIX, STAGING, Store, is_id, is_snapshot_id};
use crate::assets::AssetStore;
use crate::daemon::listen::{SOCKET_ENDING, SOCKET_FILE, TOKEN_FILE};
use crate::digest::Digest;
use crate::instance::is_instance_id;
use crate::volume::{NAMES_LOCK, STAGING_PREFIX, is_volume_id};
use crate::{PropelError, Result};
use std::collections::BTreeSet;
use std::io::ErrorKind::{NotADirectory, NotFound};
use std::path::{Path, PathBuf};

/// A session daemon's log, in its run directory; [`OLD_LOG`] is that of the one before it.
pub const SESSION_LOG: &str = "propel-serve.log";
pub const OLD_LOG: &str = "propel-serve.log.1";
/// Held while a session daemon is started, or one replaced, in the run directory.
pub const START_LOCK: &str = "start.lock";

/// A daemon's copy of the program that runs its VMs on a Mac ([`crate::vmm::settle`]).
pub(crate) const VM_HOST: &str = "vm-host";

/// Whether a name in a directory is one of Propel's, but for what a crashed writer left
/// ([`crate::fsx::is_temp_sibling`]), which always is.
type Own = fn(&str) -> bool;

/// What Propel keeps in one directory: its subdirectories, and the files directly in it, which go last and
/// in this order.
struct Kept {
    dirs: &'static [(&'static str, Own)],
    files: &'static [&'static str],
}

/// The home, but for the runtime assets.
const HOME: Kept = Kept {
    dirs: &[
        ("blobs/servers", crate::resolve::known::is_key),
        ("blobs/sha1", |n| is_hex(n, 40)),
        ("blobs/sha256", |n| is_hex(n, 64)),
        ("blobs/sha512", |n| is_hex(n, 128)),
        ("hot", is_hot),
        ("images", |n| {
            Store::image_key(n).is_some() || Store::is_image_tmp(n)
        }),
        ("instances.d", |n| {
            n.strip_suffix(".json").is_some_and(is_instance_id)
        }),
        ("patched", is_cached),
        ("recipes", |n| Digest::from_file_stem(n).is_some()),
        ("snapshots", |n| is_snapshot_id(n) || n == STAGING),
        ("verified", |n| {
            n.strip_suffix(".json").is_some_and(|n| is_hex(n, 64))
        }),
        ("volumes", |n| {
            is_volume_id(n) || n.starts_with(STAGING_PREFIX) || n == NAMES_LOCK
        }),
        ("worlds", is_cached),
    ],
    files: &[
        TOKEN_FILE,
        crate::daemon::sweep::LEGACY_LAST_USED,
        crate::remote::HOST_ID_FILE,
        super::STORE_LOCK,
    ],
};

/// Those of its directories that hold what the user made, rather than what is fetched or built again.
const MADE: &[&str] = &["images", "snapshots", "volumes"];

/// The run directory of a daemon on a Mac (Linux's is Propel's altogether), but for its locks
/// ([`Store::release_for_good`]).
const RUN: Kept = Kept {
    dirs: &[
        ("instances", crate::instance::is_vm_id),
        ("locks", |n| {
            let of = |kind| {
                n.strip_prefix(kind)
                    .and_then(|n| n.strip_suffix(".lock"))
                    .is_some_and(|n| is_hex(n, 64))
            };
            ["bake-", "patch-", "world-"].into_iter().any(of)
        }),
        ("shm/hot", is_hot),
        ("shm/staging", |n| is_id(OP_ID_PREFIX, n)),
        ("warm", |n| n.strip_suffix(".lock").is_some_and(is_snapshot_id)),
    ],
    files: &[
        super::HOT_LOCK,
        VM_HOST,
        SOCKET_FILE,
        SOCKET_ENDING,
        SESSION_LOG,
        OLD_LOG,
        START_LOCK,
    ],
};

/// `runtime/`: the assets, then the records of what is installed.
const RUNTIME: Kept = Kept {
    dirs: &[
        (".build", |_| true),
        ("dl", |n| is_hex(n, 64)),
        ("e2fsprogs", crate::assets::is_e2fsprogs),
        ("firecracker", |n| n.starts_with('v')),
        ("gvisor", |_| true),
        ("kernel", |n| n.starts_with("vmlinux-")),
        ("rootfs", |n| is_cached(n.trim_end_matches(".ext4"))),
    ],
    files: &[
        ".lock",
        crate::assets::FIRECRACKER_RECORD,
        crate::assets::GVISOR_RECORD,
        crate::assets::HVF_RECORD,
    ],
};

fn is_hex(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `name` is a hot file's ([`Store::hot_path`]).
pub(crate) fn is_hot(name: &str) -> bool {
    name.strip_suffix(".mem").is_some_and(is_snapshot_id)
}

/// Whether `name` is that of something kept by its key, or of one being made.
fn is_cached(name: &str) -> bool {
    Store::cache_key(name).is_some() || name.starts_with(IMAGE_TMP_PREFIX)
}

/// What of `dir` is Propel's; `None` if there is no such directory.
fn own_in(dir: &Path, own: Own) -> Result<Option<Vec<PathBuf>>> {
    named(dir, |n| own(n) || crate::fsx::is_temp_sibling(n))
}

/// What of `dir` has a name that is `wanted`; `None` if there is no such directory.
fn named(dir: &Path, wanted: impl Fn(&str) -> bool) -> Result<Option<Vec<PathBuf>>> {
    let failed = |e| PropelError::io("list", dir, e);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return Ok(None),
        Err(e) => return Err(failed(e)),
    };
    let mut found = Vec::new();
    for e in entries {
        let e = e.map_err(failed)?;
        if e.file_name().to_str().is_some_and(&wanted) {
            found.push(e.path());
        }
    }
    Ok(Some(found))
}

/// Whether [`Kept::remove_from`] would find something in `dir`, or remove it as it is empty (or it can't
/// be told).
fn holds(dir: &Path, own: Own) -> bool {
    let empty = || std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
    own_in(dir, own).map_or(true, |found| found.is_some_and(|f| !f.is_empty() || empty()))
}

impl Kept {
    /// Removes it all from `base`. What somebody else put in the same directories stays, and those
    /// directories with it. The files and directories directly in `base` that it was, or was in.
    fn remove_from(&self, base: &Path) -> Result<Vec<PathBuf>> {
        let mut was = BTreeSet::new();
        for (name, own) in self.dirs {
            let dir = base.join(name);
            let Some(found) = own_in(&dir, *own)? else {
                continue;
            };
            for p in &found {
                crate::fsx::remove_any(p)?;
            }
            // With the one it is in.
            let empty = dir.ancestors().take_while(|d| *d != base);
            for d in empty {
                if std::fs::remove_dir(d).is_err() {
                    break;
                }
            }
            if !found.is_empty() || !dir.exists() {
                was.extend(Path::new(name).components().next().map(|top| base.join(top)));
            }
        }
        // What a crashed writer left of one of its files, first.
        let torn = |n: &str| crate::fsx::temp_sibling_of(n).is_some_and(|of| self.files.contains(&of));
        for p in named(base, torn)?.unwrap_or_default() {
            crate::fsx::remove_any(&p)?;
            was.insert(p);
        }
        for name in self.files {
            let path = base.join(name);
            if path.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                crate::fsx::remove_any(&path)?;
                was.insert(path);
            }
        }
        Ok(was.into_iter().collect())
    }
}

impl Store {
    /// Whether there is a snapshot, an image or a volume (or it can't be told).
    pub fn has_data(&self) -> bool {
        HOME.dirs
            .iter()
            .filter(|(dir, _)| MADE.contains(dir))
            .any(|(dir, own)| match own_in(&self.home.join(dir), *own) {
                Ok(found) => found.is_some_and(|f| !f.is_empty()),
                Err(_) => true,
            })
    }

    /// Whether [`Store::remove_data`] has anything to remove: the data, or what is only kept for it.
    pub fn has_kept(&self) -> bool {
        let file = |name: &&str| self.home.join(name).is_file();
        HOME.files.iter().any(file) || HOME.dirs.iter().any(|(d, own)| holds(&self.home.join(d), *own))
    }

    /// Removes the daemon's data, which none may be using ([`Store::claim`]): its snapshots, images and
    /// volumes, and all it keeps for them. What of the home it was.
    pub fn remove_data(&self) -> Result<Vec<PathBuf>> {
        HOME.remove_from(&self.home)
    }

    /// Removes what a daemon on a Mac left in its run directory, but for its locks. What of the directory
    /// it was.
    pub fn remove_run(&self) -> Result<Vec<PathBuf>> {
        RUN.remove_from(&self.run)
    }
}

impl AssetStore {
    /// Removes all that is installed, its records last: a run after one that was cut short finds them. And
    /// the directory, if nothing else is in it. Whether there was anything.
    pub fn remove(&self) -> Result<bool> {
        let was = RUNTIME.remove_from(&self.runtime)?;
        Ok(std::fs::remove_dir(&self.runtime).is_ok() || !was.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::HotKind;
    use crate::store::{new_id, op_id};

    /// One of everything a daemon keeps, by the functions it names them with.
    fn everything(s: &Store) -> Vec<PathBuf> {
        let key: Digest = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
        let sha = crate::digest::Sha256Hex([0xcd; 32]);
        let snap = crate::store::snapshot_id();
        let mut all = vec![
            s.blob(&sha),
            s.sha512_index(&crate::digest::Sha512Hex([1; 64])),
            s.sha1_index(&[2; 20]),
            s.servers_index_dir().join("paper+1.21.4+100"),
            crate::fsx::temp_sibling(&s.blobs_dir().join("blob")),
            s.image(&key),
            s.image_meta(&key),
            s.image_tmp("op_1"),
            s.patched(&key).join("libraries/a.jar"),
            s.patched_meta(&key),
            s.patched_tmp("op_1"),
            s.world(&key),
            s.world_meta(&key),
            s.world_tmp("op_1"),
            s.recipe_dir(&key).join("recipe.json"),
            s.snapshot_dir(&snap).join("manifest.json"),
            s.snapshot_staging("op_1").join("mem"),
            s.verified_dir().join(format!("{}.json", "0a".repeat(32))),
            s.lock_file(),
            s.home.join(TOKEN_FILE),
            s.home.join(crate::remote::HOST_ID_FILE),
            s.home.join(crate::daemon::sweep::LEGACY_LAST_USED),
            crate::instance::persisted_dir(s).join(format!("{}.json", new_id("ins_"))),
            crate::volume::dir(s, &new_id("vol_")).join("volume.json"),
            s.home.join("volumes/.staging-x/volume.json"),
            s.home.join("volumes/.names.lock"),
        ];
        all.push(s.hot_path(&HotKind::Disk, &snap));
        for p in &all {
            std::fs::create_dir_all(crate::fsx::parent_dir(p)).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        all
    }

    fn listed(s: &Store) -> Vec<String> {
        let mut v: Vec<_> = std::fs::read_dir(&s.home)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn all_of_the_data_goes_and_nothing_of_anybody_elses() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(&d.path().join("home"), &d.path().join("run"));
        let nothing = || !s.has_data() && !s.has_kept() && s.remove_data().unwrap().is_empty();
        assert!(nothing(), "no home");
        everything(&s);
        assert!(s.has_data() && s.has_kept());
        let was = listed(&s);
        let gone: Vec<_> = s.remove_data().unwrap();
        assert_eq!(gone, was.iter().map(|n| s.home.join(n)).collect::<Vec<_>>());
        assert!(listed(&s).is_empty(), "{:?}", listed(&s));
        assert!(nothing());
        // What a daemon that never made anything leaves: no data, but all of it goes.
        std::fs::create_dir(s.home.join("snapshots")).unwrap();
        assert!(!s.has_data() && s.has_kept());
        assert_eq!(s.remove_data().unwrap(), [s.home.join("snapshots")]);
        std::fs::write(s.home.join(TOKEN_FILE), "x").unwrap();
        assert!(!s.has_data() && s.has_kept());
        assert_eq!(s.remove_data().unwrap(), [s.home.join(TOKEN_FILE)]);

        // A home that has more in it, under the same names.
        let own = everything(&s);
        let theirs = [
            "images/holiday.png",
            "worlds/survival/level.dat",
            "snapshots/before the move/level.dat",
            "volumes/backup.tar",
            "worlds/.lock.tmp",
            "blobs/notes",
            "hot/sauce.txt",
            "patched/server.jar",
            "server.properties",
        ]
        .map(|p| s.home.join(p));
        for p in &theirs {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "theirs").unwrap();
        }
        assert!(s.remove_data().unwrap().contains(&s.home.join("worlds")));
        assert!(own.iter().all(|p| !p.exists()));
        assert!(theirs.iter().all(|p| p.is_file()));
        assert_eq!(
            listed(&s),
            [
                "blobs",
                "hot",
                "images",
                "patched",
                "server.properties",
                "snapshots",
                "volumes",
                "worlds"
            ]
        );
        assert!(nothing());
        // A file where a directory of Propel's would be isn't Propel's.
        std::fs::write(s.home.join("recipes"), "theirs").unwrap();
        assert!(s.remove_data().unwrap().is_empty() && s.home.join("recipes").is_file());
    }

    #[test]
    fn a_run_directory_and_the_runtime_assets_go_by_name_too() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path(), &d.path().join("run"));
        let a = AssetStore::new(&s.home);
        assert!(s.remove_run().unwrap().is_empty() && !a.remove().unwrap());
        let key: Digest = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
        let snap = crate::store::snapshot_id();
        let put = |paths: &[PathBuf]| {
            for p in paths {
                std::fs::create_dir_all(crate::fsx::parent_dir(p)).unwrap();
                std::fs::write(p, "x").unwrap();
            }
        };
        let run = [
            crate::instance::dir_of(&s.run, &new_id("ins_")).join("state.json"),
            crate::instance::dir_of(&s.run, &new_id("bake-")).join("boot.log"),
            crate::instance::dir_of(&s.run, &new_id("bld-")).join("boot.log"),
            crate::instance::dir_of(&s.run, &crate::boot::debug_instance_id()).join("boot.log"),
            s.bake_lock(&key),
            s.patch_lock(&key),
            s.world_lock(&key),
            crate::snapshots::tier_lock_path(&s, &snap),
            s.shm_hot(&snap),
            s.shm_staging(&op_id()).join("mem"),
            s.hot_lock(),
            s.run.join(VM_HOST),
            crate::fsx::temp_sibling(&s.run.join("shm/hot/x")),
            crate::fsx::temp_sibling(&s.run.join(VM_HOST)),
        ];
        let runtime = [
            a.dl(&crate::digest::Sha256Hex([1; 32])),
            a.kernel("6.1.155", crate::manifest::Arch::Aarch64),
            a.rootfs(&key),
            a.runtime.join("rootfs/.tmp-1-2.ext4"),
            a.build_dir().join("x/y"),
            a.runtime.join("e2fsprogs/1.47.4-1-0123456789ab/mke2fs"),
            a.runtime.join(".lock"),
            crate::fsx::temp_sibling(&a.installed_lock_for(propel_proto::api::BackendId::Hvf)),
            a.installed_lock_for(propel_proto::api::BackendId::Hvf),
        ];
        put(&run);
        put(&runtime);
        // (Windows makes no links, and installs none of these.)
        #[cfg(unix)]
        for link in [
            a.current_e2fsprogs(),
            crate::fsx::temp_sibling(&a.current_e2fsprogs()),
        ] {
            crate::fsx::symlink("1.47.4-1-0123456789ab", &link).unwrap();
        }
        assert_eq!(s.remove_run().unwrap().len(), 7);
        assert_eq!(std::fs::read_dir(&s.run).unwrap().count(), 0);
        assert!(a.remove().unwrap() && !a.runtime.exists());
        // A plugin project has a server in `run`; a launcher keeps its Java in `runtime`.
        let theirs = [
            s.run.join("server.properties"),
            s.run.join(".cache.tmp"),
            crate::fsx::temp_sibling(&s.run.join("options.txt")),
            s.run.join("instances/mine/options.txt"),
            s.run.join("instances/bake-off/options.txt"),
            a.runtime.join("java/release"),
            a.runtime.join("e2fsprogs/mke2fs.conf"),
        ];
        put(&theirs);
        put(&run);
        put(&runtime);
        assert!(s.remove_run().is_ok() && a.remove().unwrap());
        assert!(run.iter().chain(&runtime).all(|p| !p.exists()));
        assert!(theirs.iter().all(|p| p.is_file()));
    }
}
