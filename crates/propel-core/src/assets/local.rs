//! [`LocalBuildProvider`] (v0.1): downloads every pinned input into `runtime/dl/` (verified,
//! cached by sha256), installs Firecracker and the kernel, and builds the rootfs on this host
//! (spec §2.4).

use super::download::{
    Expected, Fail, Http, Transport, VerifyError, download_failed, fetch_verified, is_verified,
    write_verified,
};
use super::installed::{InstalledAssets, InstalledE2fsprogs, InstalledFile};
use super::rootfs::{self, TarMapping};
use super::{
    AssetPlan, AssetProvider, AssetStore, DownloadStats, E2fsprogsAsset, Layer, Progress, ProviderKind,
    RuntimeAssets, oci,
};
use crate::{PropelError, fsx};
use propel_proto::api::BackendId;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug)]
pub struct LocalBuildProvider {
    pub http: Http,
    /// Keep layer uid/gid when extracting (true when running as root, which `propel-engine setup`
    /// requires; tests run without it).
    pub preserve_owner: bool,
    /// Packs the staged tree into an image (`mke2fs -d`; tests substitute a recorder).
    pub pack: Pack,
    /// The e2fsprogs there are without a download (tests: none, or made up).
    pub e2fsprogs: fn() -> Option<crate::tool::Source>,
}

/// `(tree, image, assets_hash) → image MiB`.
pub type Pack = fn(&Path, &Path, &crate::digest::Digest) -> crate::Result<u64>;

impl LocalBuildProvider {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        LocalBuildProvider {
            http: Http::new(transport),
            preserve_owner: crate::is_root(),
            pack: rootfs::mke2fs,
            e2fsprogs: crate::tool::Source::find,
        }
    }
}

/// Removes a scratch directory when dropped (success or failure), and its parent `.build/` once
/// no other run's scratch is left in it.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        if let Some(parent) = self.0.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

/// `runtime/.lock`, waited for, so two concurrent `setup`s don't interleave.
fn install_lock(store: &AssetStore) -> crate::Result<crate::fsx::FileLock> {
    crate::fsx::lock_file(&store.runtime.join(".lock"))
}

fn op_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

/// The prefix of an image being packed in `rootfs/`; one left behind is a crashed run's.
const PACKING_PREFIX: &str = ".tmp-";

/// Removes what crashed runs leave behind. Only called under the install lock, so nothing else
/// is writing there.
fn sweep_leftovers(store: &AssetStore) {
    let _ = fs::remove_dir_all(store.build_dir());
    let Ok(rd) = fs::read_dir(store.runtime.join("rootfs")) else {
        return;
    };
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().starts_with(PACKING_PREFIX) {
            let _ = fs::remove_file(e.path());
        }
    }
}

fn gunzip(p: &Path) -> crate::Result<impl Read> {
    let f = fs::File::open(p).map_err(|e| PropelError::io("open", p, e))?;
    Ok(flate2::read::MultiGzDecoder::new(
        std::io::BufReader::with_capacity(1 << 20, f),
    ))
}

/// Where an input comes from.
#[derive(Debug, Clone)]
enum Source<'a> {
    Url(&'a str),
    Layer(&'a Layer),
}

/// One pinned input this run needs in `runtime/dl/`.
#[derive(Debug, Clone)]
struct Input<'a> {
    what: String,
    source: Source<'a>,
    want: Expected,
}

impl LocalBuildProvider {
    /// A verified `runtime/dl/` entry for `i`, downloaded on a miss. `Ok(None)` = cache hit.
    fn fetch(&self, store: &AssetStore, plan: &AssetPlan, i: &Input) -> crate::Result<Option<u64>> {
        let dst = store.dl(&i.want.sha256);
        if is_verified(&dst, &i.want.sha256)? {
            return Ok(None);
        }
        match i.source {
            Source::Url(url) => fetch_verified(&self.http, url, &[], &i.want, &dst),
            Source::Layer(l) => oci::fetch_blob(&self.http, &plan.sources, l, &dst),
        }
        .map(Some)
    }

    /// Fetches every input in parallel; returns their `runtime/dl/` paths, in order.
    fn fetch_all(
        &self,
        store: &AssetStore,
        plan: &AssetPlan,
        inputs: &[Input],
        stats: &mut DownloadStats,
        p: &dyn Progress,
    ) -> crate::Result<Vec<PathBuf>> {
        for i in inputs {
            p.step(&format!("Fetching {}", i.what));
        }
        let results: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = inputs
                .iter()
                .map(|i| s.spawn(move || self.fetch(store, plan, i)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(PropelError::internal("a download thread panicked")))
                })
                .collect()
        });
        for r in results {
            match r? {
                Some(n) => {
                    stats.downloads += 1;
                    stats.bytes += n;
                }
                None => stats.cached += 1,
            }
        }
        Ok(inputs.iter().map(|i| store.dl(&i.want.sha256)).collect())
    }

    /// The e2fsprogs `pin` names, installed and in use. Where they can't be had, the ones there are do
    /// instead, and the answer says why; without any it is `download_failed`. An archive that isn't the
    /// pinned one always is.
    fn ensure_e2fsprogs(
        &self,
        store: &AssetStore,
        pin: &E2fsprogsAsset,
        stats: &mut DownloadStats,
        p: &dyn Progress,
    ) -> crate::Result<InstalledE2fsprogs> {
        let mut done = InstalledE2fsprogs {
            version: pin.version.clone(),
            sha256: pin.sha256,
            programs: Vec::new(),
            missing: None,
        };
        let dir = store.e2fsprogs(pin);
        if whole_e2fsprogs(&dir) {
            use_e2fsprogs(store, &dir)?;
            return done.with_programs(store);
        }
        // Damaged: nobody is to run these any more.
        fsx::remove_any(&dir)?;
        let tgz = store.dl(&pin.sha256);
        if is_verified(&tgz, &pin.sha256)? {
            stats.cached += 1;
        } else {
            p.step(&format!("Fetching e2fsprogs {}", pin.version));
            let got = self
                .http
                .download(&pin.url, &[], &Expected::sha256(pin.sha256), &tgz);
            let why = match got {
                Ok(n) => {
                    stats.downloads += 1;
                    stats.bytes += n;
                    None
                }
                Err(Fail::Status(r)) => Some(format!("HTTP {}", r.status)),
                Err(Fail::Exhausted(why)) => Some(why),
                Err(Fail::Fatal(e)) => return Err(e),
            };
            if let Some(why) = why {
                let failed = |why: String| download_failed(&pin.url, why);
                // Those of another pin may do, but whole.
                if let Ok(old) = fs::read_link(store.current_e2fsprogs())
                    && old.to_str().is_some_and(super::is_e2fsprogs)
                    && let old = store.current_e2fsprogs().with_file_name(old)
                    && !whole_e2fsprogs(&old)
                {
                    fsx::remove_any(&old)?;
                }
                let Some(others) = (self.e2fsprogs)() else {
                    return Err(failed(format!(
                        "{why}. Servers' disks are made with these programs, and no other e2fsprogs are installed here: try again later, or run `{}` first",
                        crate::tool::E2FSPROGS_INSTALL
                    )));
                };
                let why = failed(why).to_string();
                p.step(&format!("Going on with {others}: {why}"));
                done.missing = Some(why);
                return Ok(done);
            }
        }
        p.step(&format!("Installing e2fsprogs {}", pin.version));
        install_e2fsprogs(&tgz, pin, store, &dir)?;
        use_e2fsprogs(store, &dir)?;
        done.with_programs(store)
    }

    /// Steps 2–5: extracts the layers, the JDK and the fonts, overlays the payload, `mke2fs -d`,
    /// publishes `rootfs/sha256-<hex>.ext4` read-only.
    fn build_rootfs(
        &self,
        store: &AssetStore,
        plan: &AssetPlan,
        layers: &[PathBuf],
        jdk_tgz: &Path,
        fonts_zip: &Path,
        p: &dyn Progress,
    ) -> crate::Result<PathBuf> {
        let hash = plan.assets_hash();
        let img = store.rootfs(&hash);
        let op = op_id();
        let scratch = Scratch(store.build_dir().join(&op));
        let root = scratch.0.join("root");
        fs::create_dir_all(&root).map_err(|e| PropelError::io("mkdir", &root, e))?;
        fsx::chmod(&root, 0o755)?;
        p.step(&format!(
            "Building the guest root filesystem ({})",
            plan.base_image
        ));
        for l in layers {
            rootfs::apply_tar(
                &root,
                gunzip(l)?,
                &TarMapping {
                    strip: None,
                    prefix: None,
                    whiteouts: true,
                    preserve_owner: self.preserve_owner,
                },
            )?;
        }
        rootfs::apply_tar(
            &root,
            gunzip(jdk_tgz)?,
            &TarMapping {
                strip: Some(&plan.jdk.strip),
                prefix: Some(rootfs::JDK_DIR),
                whiteouts: false,
                preserve_owner: false,
            },
        )?;
        if !root.join(rootfs::JDK_DIR).join("bin/java").is_file() {
            return Err(PropelError::Internal(format!(
                "the JDK tarball has no {}/bin/java",
                plan.jdk.strip
            )));
        }
        rootfs::install_fonts(&root, fonts_zip, &plan.fonts.strip, self.preserve_owner)?;
        rootfs::overlay_payload(&root, &plan.payload, self.preserve_owner)?;
        let dir = fsx::parent_dir(&img);
        fs::create_dir_all(dir).map_err(|e| PropelError::io("mkdir", dir, e))?;
        let tmp = dir.join(format!("{PACKING_PREFIX}{op}.ext4"));
        let result = (self.pack)(&root, &tmp, &hash).and_then(|_| {
            fsx::chmod(&tmp, 0o444)?;
            fs::rename(&tmp, &img).map_err(|e| PropelError::io("rename", &img, e))
        });
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result.map(|()| img)
    }
}

/// Extracts one member of a verified `.tgz` into `dst`, streamed through [`write_verified`]: it
/// must hash to `want` (`download_failed` naming `source` if not).
pub fn extract_member(
    tgz: &Path,
    source: &str,
    member: &str,
    dst: &Path,
    want: &Expected,
) -> crate::Result<()> {
    let mut ar = tar::Archive::new(gunzip(tgz)?);
    let entries = ar.entries().map_err(|e| PropelError::io("read", tgz, e))?;
    for e in entries {
        let e = e.map_err(|er| PropelError::io("read", tgz, er))?;
        if e.path().ok().as_deref() != Some(Path::new(member)) {
            continue;
        }
        return match write_verified(e, dst, want) {
            Ok(_) => Ok(()),
            Err(VerifyError::Read(er)) => Err(PropelError::io("read", tgz, er)),
            Err(VerifyError::Mismatch(m)) => Err(download_failed(source, format!("{member}: {m}"))),
            Err(VerifyError::Local(er)) => Err(er),
        };
    }
    Err(PropelError::Internal(format!(
        "{} has no member {member}",
        tgz.display()
    )))
}

/// The member of gVisor's release tarball the backend needs besides `gvisor-bin/` (the
/// containerd shim is left out).
const RUNSC: &str = "runsc";
const GVISOR_BIN: &str = "gvisor-bin/";

/// Unpacks gVisor's verified release `.tar.zstd` into `dir`: `runsc` (which must hash to
/// `runsc_sha256`, else `download_failed` naming `source`) and every `gvisor-bin/` sidecar it
/// execs. Built in a temporary sibling and renamed into place, so a present `runsc` means a
/// complete directory.
pub fn install_gvisor(
    tar: &Path,
    source: &str,
    runsc_sha256: crate::digest::Sha256Hex,
    dir: &Path,
) -> crate::Result<()> {
    let parent = fsx::parent_dir(dir);
    fs::create_dir_all(parent).map_err(|e| PropelError::io("mkdir", parent, e))?;
    let tmp = fsx::temp_sibling(dir);
    let _ = fs::remove_dir_all(&tmp);
    let result = (|| {
        fs::create_dir_all(tmp.join(GVISOR_BIN)).map_err(|e| PropelError::io("mkdir", &tmp, e))?;
        let f = fs::File::open(tar).map_err(|e| PropelError::io("open", tar, e))?;
        let z = zstd::stream::read::Decoder::new(f).map_err(|e| PropelError::io("read", tar, e))?;
        let mut ar = tar::Archive::new(z);
        let mut found = false;
        for e in ar.entries().map_err(|e| PropelError::io("read", tar, e))? {
            let e = e.map_err(|er| PropelError::io("read", tar, er))?;
            let name = e
                .path()
                .map_err(|er| PropelError::io("read", tar, er))?
                .to_string_lossy()
                .into_owned();
            let name = name.trim_start_matches("./").to_owned();
            if name == RUNSC {
                let want = Expected {
                    sha256: runsc_sha256,
                    size: None,
                    mode: 0o755,
                };
                match write_verified(e, &tmp.join(RUNSC), &want) {
                    Ok(_) => found = true,
                    Err(VerifyError::Read(er)) => return Err(PropelError::io("read", tar, er)),
                    Err(VerifyError::Mismatch(m)) => {
                        return Err(download_failed(source, format!("{RUNSC}: {m}")));
                    }
                    Err(VerifyError::Local(er)) => return Err(er),
                }
            } else if let Some(bin) = name.strip_prefix(GVISOR_BIN)
                && !bin.is_empty()
                && !bin.contains('/')
                && e.header().entry_type().is_file()
            {
                let dst = tmp.join(GVISOR_BIN).join(bin);
                let mut out = fs::File::create(&dst).map_err(|er| PropelError::io("create", &dst, er))?;
                std::io::copy(&mut { e }, &mut out).map_err(|er| PropelError::io("write", &dst, er))?;
                fsx::fsync(&out).map_err(|er| PropelError::io("sync", &dst, er))?;
                fsx::chmod(&dst, 0o755)?;
            }
        }
        if !found {
            return Err(download_failed(source, format!("the tarball has no {RUNSC}")));
        }
        let _ = fs::remove_dir_all(dir);
        fs::rename(&tmp, dir).map_err(|e| PropelError::io("rename", dir, e))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

/// The sums of the programs in a directory of e2fsprogs, by which it is known to be whole whatever is
/// recorded: another build may have installed its own since.
const E2FSPROGS_SUMS: &str = "SHA256SUMS";

/// Whether the e2fsprogs in `dir` are all there, as they were installed.
fn whole_e2fsprogs(dir: &Path) -> bool {
    let sums = fs::read_to_string(dir.join(E2FSPROGS_SUMS)).unwrap_or_default();
    crate::tool::E2FSPROGS.iter().all(|name| {
        let mut lines = sums.lines().filter_map(|l| l.split_once("  "));
        let sum = lines.find(|(_, n)| n == name).and_then(|(s, _)| s.parse().ok());
        sum.is_some_and(|sum| is_verified(&dir.join(name), &sum).unwrap_or(false))
    })
}

/// Unpacks the verified archive `tgz` and renames it to `dir`, which isn't there: a directory is whole
/// from its first moment, and is never put in the place of another.
fn install_e2fsprogs(tgz: &Path, pin: &E2fsprogsAsset, store: &AssetStore, dir: &Path) -> crate::Result<()> {
    let scratch = Scratch(store.build_dir().join(op_id()));
    let new = scratch.0.join("e2fsprogs");
    fs::create_dir_all(&new).map_err(|e| PropelError::io("mkdir", &new, e))?;
    rootfs::apply_tar(
        &new,
        gunzip(tgz)?,
        &TarMapping {
            strip: Some(&pin.strip),
            prefix: None,
            whiteouts: false,
            preserve_owner: false,
        },
    )?;
    let mut sums = String::new();
    for name in crate::tool::E2FSPROGS {
        let path = new.join(name);
        let f = fs::File::open(&path)
            .map_err(|_| download_failed(&pin.url, format!("the archive has no {}/{name}", pin.strip)))?;
        fsx::fsync(&f).map_err(|e| PropelError::io("sync", &path, e))?;
        sums += &format!("{}  {name}\n", InstalledFile::record(&path)?.sha256);
    }
    fsx::write_atomic(&new.join(E2FSPROGS_SUMS), sums.as_bytes(), 0o644)?;
    let parent = fsx::parent_dir(dir);
    fs::create_dir_all(parent).map_err(|e| PropelError::io("mkdir", parent, e))?;
    fs::rename(&new, dir).map_err(|e| PropelError::io("rename", dir, e))
}

/// Has the e2fsprogs in `dir` be the current ones, at once: who runs one meanwhile gets it from there or
/// from where the link went before.
fn use_e2fsprogs(store: &AssetStore, dir: &Path) -> crate::Result<()> {
    let current = store.current_e2fsprogs();
    let name = Path::new(dir.file_name().unwrap_or_default());
    if fs::read_link(&current).is_ok_and(|to| to == name) {
        return Ok(());
    }
    let link = fsx::temp_sibling(&current);
    fsx::symlink(name, &link)
        .and_then(|()| fs::rename(&link, &current))
        .map_err(|e| {
            let _ = fs::remove_file(&link);
            PropelError::io("link", &current, e)
        })
}

impl InstalledE2fsprogs {
    /// With the current programs, which are the ones it names.
    fn with_programs(mut self, store: &AssetStore) -> crate::Result<InstalledE2fsprogs> {
        let dir = store.current_e2fsprogs();
        let programs = crate::tool::E2FSPROGS.map(|name| InstalledFile::record(&dir.join(name)));
        self.programs = programs.into_iter().collect::<crate::Result<_>>()?;
        Ok(self)
    }
}

/// Publishes the verified file `src` at `dst` with `mode`: a hard link when both share a
/// filesystem (the download cache and the runtime do), a copy otherwise.
fn install_verified(src: &Path, dst: &Path, mode: u32) -> crate::Result<()> {
    let dir = fsx::parent_dir(dst);
    fs::create_dir_all(dir).map_err(|e| PropelError::io("mkdir", dir, e))?;
    let tmp = fsx::temp_sibling(dst);
    let result = fs::hard_link(src, &tmp)
        .or_else(|_| fs::copy(src, &tmp).map(|_| ()))
        .map_err(|e| PropelError::io("install", dst, e))
        .and_then(|()| fsx::chmod(&tmp, mode))
        .and_then(|()| fs::rename(&tmp, dst).map_err(|e| PropelError::io("rename", dst, e)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

impl AssetProvider for LocalBuildProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::LocalBuild
    }

    fn ensure(
        &self,
        plan: &AssetPlan,
        store: &AssetStore,
        p: &dyn Progress,
    ) -> crate::Result<(RuntimeAssets, DownloadStats)> {
        if plan.payload.guest_init.is_empty() {
            return Err(PropelError::dev_build());
        }
        fs::create_dir_all(&store.runtime).map_err(|e| PropelError::io("mkdir", &store.runtime, e))?;
        let _lock = install_lock(store)?;
        sweep_leftovers(store);
        let mut stats = DownloadStats::default();
        // First: the rootfs is packed with them.
        let e2fsprogs = match &plan.e2fsprogs {
            Some(pin) => Some(self.ensure_e2fsprogs(store, pin, &mut stats, p)?),
            None => None,
        };

        let hash = plan.assets_hash();
        let gvisor = plan.gvisor.as_ref();
        let fc = store.firecracker(&plan.firecracker_version, plan.arch);
        let kernel = store.kernel(&plan.kernel_version, plan.arch);
        let runsc = gvisor.map(|(v, _)| store.runsc(v, plan.arch));
        let img = store.rootfs(&hash);
        let fc_bin = Expected {
            sha256: plan.firecracker.binary_sha256,
            size: None,
            mode: 0o755,
        };
        // A gVisor plan installs neither Firecracker nor its kernel, one for macOS the kernel.
        let has_fc = plan.backend == BackendId::Firecracker;
        let has_kernel = plan.backend != BackendId::Gvisor;
        let need_fc = has_fc && !is_verified(&fc, &fc_bin.sha256)?;
        let need_kernel = has_kernel && !is_verified(&kernel, &plan.kernel.sha256)?;
        // Published as a whole directory (rename): a verified `runsc` means its sidecars are there.
        let need_runsc = match (&runsc, gvisor) {
            (Some(r), Some((_, g))) => !is_verified(r, &g.binary_sha256)?,
            _ => false,
        };
        // Published atomically and read-only: present means complete.
        let need_rootfs = !img.is_file();

        // Only what is missing is fetched: a run that just rebuilds nothing downloads nothing.
        let mut inputs = Vec::new();
        if need_fc {
            inputs.push(Input {
                what: format!("Firecracker {}", plan.firecracker_version),
                source: Source::Url(&plan.firecracker.url),
                want: Expected::sha256(plan.firecracker.sha256),
            });
        }
        if need_kernel {
            inputs.push(Input {
                what: format!("guest kernel {}", plan.kernel_version),
                source: Source::Url(&plan.kernel.url),
                want: Expected::sha256(plan.kernel.sha256),
            });
        }
        if need_runsc && let Some((version, g)) = gvisor {
            inputs.push(Input {
                what: format!("gVisor {version}"),
                source: Source::Url(&g.url),
                want: Expected::sha256(g.sha256),
            });
        }
        if need_rootfs {
            inputs.push(Input {
                what: format!("Temurin {}", plan.jdk_version),
                source: Source::Url(&plan.jdk.url),
                want: Expected::sha256(plan.jdk.sha256),
            });
            inputs.push(Input {
                what: format!("DejaVu fonts {}", plan.fonts.version),
                source: Source::Url(&plan.fonts.url),
                want: Expected::sha256(plan.fonts.sha256),
            });
            inputs.extend(plan.base.layers.iter().map(|l| Input {
                what: format!("{} layer {}", plan.base_image, l.digest.short()),
                source: Source::Layer(l),
                want: Expected {
                    size: Some(l.size),
                    ..Expected::sha256(l.digest.into())
                },
            }));
        }
        let mut fetched = self.fetch_all(store, plan, &inputs, &mut stats, p)?.into_iter();

        if need_fc {
            let tgz = fetched.next().expect("fetched in order");
            p.step(&format!("Installing Firecracker {}", plan.firecracker_version));
            extract_member(
                &tgz,
                &plan.firecracker.url,
                &plan.firecracker.member,
                &fc,
                &fc_bin,
            )?;
        }
        if need_kernel {
            let dl = fetched.next().expect("fetched in order");
            install_verified(&dl, &kernel, 0o444)?;
        }
        if need_runsc && let (Some((version, g)), Some(r)) = (gvisor, &runsc) {
            let tar = fetched.next().expect("fetched in order");
            p.step(&format!("Installing gVisor {version}"));
            install_gvisor(&tar, &g.url, g.binary_sha256, fsx::parent_dir(r))?;
        }
        if need_rootfs {
            let jdk = fetched.next().expect("fetched in order");
            let fonts = fetched.next().expect("fetched in order");
            let layers: Vec<PathBuf> = fetched.collect();
            self.build_rootfs(store, plan, &layers, &jdk, &fonts, p)?;
        }
        p.step("Recording installed assets");
        let runtime = RuntimeAssets {
            assets_hash: hash,
            firecracker: has_fc
                .then(|| InstalledFile::verified(&fc, fc_bin.sha256))
                .transpose()?,
            kernel: has_kernel
                .then(|| InstalledFile::verified(&kernel, plan.kernel.sha256))
                .transpose()?,
            runsc: match (gvisor, &runsc) {
                (Some((_, g)), Some(r)) => Some(InstalledFile::verified(r, g.binary_sha256)?),
                _ => None,
            },
            e2fsprogs,
            rootfs: InstalledFile::record(&img)?,
        };
        InstalledAssets::new(plan, self.kind(), &runtime).write(store)?;
        Ok((runtime, stats))
    }
}

#[cfg(all(test, unix))]
mod tests;
