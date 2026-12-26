//! `propel-engine build` (spec §5.4): the client checks the recipe, uploads its local inputs and
//! asks the daemon to build, rendering the progress it streams; it writes the `propel.lock` the
//! daemon resolved next to the recipe.

use crate::cli::{BuildArgs, StoreArg};
use crate::client::Client;
use crate::ui::{Layout, Spinner, Style};
use crate::{Out, emit_json};
use propel_core::lock::{LOCK_FILE, Lock};
use propel_core::manifest::Manifest;
use propel_core::recipe::Recipe;
use propel_core::resolve::uploads::LocalInputs;
use propel_core::{PropelError, Result};
use propel_proto::api::{BuildEvent, CreateSnapshotRequest, Snapshot, Store, UploadedInputs};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The recipe and its lock, as read from disk.
#[derive(Debug)]
pub struct Loaded {
    pub recipe: Recipe,
    pub dir: PathBuf,
    pub origin: String,
    pub lock_path: PathBuf,
    pub lock: Option<Lock>,
    /// The snapshot name when neither `--name` nor the recipe gives one: the directory's.
    pub dir_name: Option<String>,
}

/// The snapshot name directory `dir` gives (`My Server/` → `my-server`), as `propel-engine init`
/// does.
pub fn dir_name(dir: &Path) -> Option<String> {
    let abs = std::fs::canonicalize(dir).ok()?;
    abs.file_name()
        .and_then(|n| n.to_str())
        .and_then(propel_core::scaffold::name_from_dir)
}

/// Reads `propel.lock` next to the recipe, when there is one.
pub fn read_lock(path: &Path) -> Result<Option<Lock>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Lock::from_toml(&text, Some(&path.display().to_string())).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(PropelError::io("read", path, e)),
    }
}

/// `propel.lock`, given the recipe directory's owner so a `sudo propel-engine build` leaves a lock
/// the user can commit and edit. The lock is written either way; a failed chown is returned as a
/// warning (the build itself succeeded).
pub fn write_lock(path: &Path, lock: &Lock) -> Result<Option<String>> {
    propel_core::fsx::write_atomic(path, lock.to_toml().as_bytes(), 0o644)?;
    #[cfg(unix)]
    if let Ok(md) = std::fs::metadata(propel_core::fsx::parent_dir(path)) {
        use std::os::unix::fs::MetadataExt;
        let ours = std::fs::metadata(path).map(|f| (f.uid(), f.gid())).ok();
        if md.uid() != 0
            && ours != Some((md.uid(), md.gid()))
            && let Err(e) = std::os::unix::fs::chown(path, Some(md.uid()), Some(md.gid()))
        {
            return Ok(Some(format!(
                "{} is owned by root ({e}); `sudo chown {}:{} {}` hands it back",
                path.display(),
                md.uid(),
                md.gid(),
                path.display()
            )));
        }
    }
    Ok(None)
}

pub fn load(a: &BuildArgs) -> Result<Loaded> {
    let path = crate::recipe_path(&a.recipe_arg());
    let mut recipe = crate::check_recipe(&path, a.name.as_deref())?;
    if a.no_layers {
        recipe.snapshot.layers = Some(false);
    }
    let dir = propel_core::fsx::parent_dir(&path).to_path_buf();
    let lock_path = dir.join(LOCK_FILE);
    let lock = read_lock(&lock_path)?;
    let dir_name = if a.name.is_none() && recipe.name.is_none() {
        dir_name(&dir)
    } else {
        None
    };
    Ok(Loaded {
        origin: path.display().to_string(),
        recipe,
        dir,
        lock_path,
        lock,
        dir_name,
    })
}

/// A path as a human typed it: `./propel.lock` → `propel.lock`.
fn shown(p: &Path) -> String {
    let p = p.strip_prefix(".").unwrap_or(p);
    p.display().to_string()
}

/// What whoever builds should know of how the plugins got into the new snapshot `m`: that all started with the
/// server though there might have been a quicker way, or that a late one had a problem.
fn layers_note(m: &Manifest) -> Option<String> {
    let l = propel_core::layers::layering(m)?;
    if let Some(why) = propel_core::layers::worth_saying(&l) {
        return Some(format!("whole build: {why}"));
    }
    let problems = crate::snapshots::late_problems(&l);
    let (first, rest) = problems.split_first()?;
    let more = match rest.len() {
        0 => String::new(),
        n => format!(
            " (and {n} more: propel-engine snapshots inspect {})",
            m.name.as_ref().unwrap_or(&m.id)
        ),
    };
    Some(format!("late plugins: {first}{more}"))
}

/// Human summary of a build: `✓ name  snapshot ready  522 MiB  36.2s` (or `up to date
/// (cached)`), the lock when it was written; the id, timings and tiers with `verbose`.
pub fn summary(
    m: &Manifest,
    cached: bool,
    lock_written: Option<&Path>,
    took: std::time::Duration,
    s: Style,
    verbose: bool,
) -> Vec<String> {
    let mem = &m.artifacts.mem;
    let name = m
        .name
        .as_deref()
        .unwrap_or_else(|| crate::instances::short_id(&m.id));
    let mut v = vec![if cached {
        format!(
            "{} {}  up to date {}",
            s.ok("✓"),
            s.strong(name),
            s.dim("(cached)")
        )
    } else {
        format!(
            "{} {}  snapshot ready  {}  {}",
            s.ok("✓"),
            s.strong(name),
            crate::snapshots::human_bytes(mem.nonzero_bytes),
            s.ok(crate::ui::elapsed(took))
        )
    }];
    if verbose {
        v.push(s.dim(format!("  id {}", m.id)));
        if !cached {
            let st = |k: &str| m.stats.get(k).and_then(serde_json::Value::as_f64);
            let secs = |k: &str| st(k).map_or("–".to_owned(), |ms| format!("{:.1} s", ms / 1e3));
            let started = if m.stats.contains_key("restore_ms") {
                let restored = format!("base restored in {}", secs("restore_ms"));
                // None are, if the recipe only lost some.
                if m.stats.contains_key("load_plugins_ms") {
                    format!("{restored}  ·  plugins loaded in {}", secs("load_plugins_ms"))
                } else {
                    restored
                }
            } else {
                let bake = if m.stats.contains_key("bake_ms") {
                    secs("bake_ms")
                } else if m.stats.contains_key("image_ms") {
                    // Single boot: the image was packed, and the snapshot boot first-started it.
                    format!("none ({} single boot)", secs("image_ms"))
                } else {
                    "cached".to_owned()
                };
                format!("bake {bake}  ·  boot→ready {}", secs("boot_to_ready_ms"))
            };
            v.push(s.dim(format!(
                "  {started}  ·  snapshot path {}",
                secs("critical_path_ms")
            )));
            for (i, l) in crate::snapshots::layers_lines(m).iter().enumerate() {
                v.push(s.dim(if i == 0 {
                    format!("  plugins: {l}")
                } else {
                    format!("    {l}")
                }));
            }
        }
        let hot = mem
            .tiers
            .hot
            .as_ref()
            .map_or("none".to_owned(), |h| format!("{} {}", h.kind, h.path));
        v.push(s.dim(format!(
            "  memory {} MiB ({} MiB non-zero)  ·  hot {hot}",
            mem.bytes >> 20,
            mem.nonzero_bytes >> 20
        )));
        v.push(s.dim(match &mem.tiers.disk {
            Some(d) => format!("  disk tier {} · {} MiB ({})", d.state, d.bytes >> 20, d.format),
            None => "  disk tier none (--store memory: lost on reboot)".to_owned(),
        }));
    } else if !cached {
        // The progress lines said it, and are gone.
        v.extend(layers_note(m).map(|l| s.dim(format!("  {l}"))));
        if mem.tiers.disk.is_none() {
            v.push(s.dim("  memory only (--store memory): lost on reboot"));
        }
    }
    // Of a cached one too: whoever builds may never have seen it, and the first player waits all the same.
    v.extend(crate::snapshots::join_problem(m).map(|p| s.dim(format!("  {p}"))));
    if let Some(p) = lock_written {
        v.push(s.dim(format!("  wrote {}", shown(p))));
    }
    v
}

/// The build request a command line asks for, with the recipe as JSON (shorthand expanded) and
/// the lock the client has.
pub fn request(a: &BuildArgs, l: &Loaded, inputs: Option<UploadedInputs>) -> Result<CreateSnapshotRequest> {
    Ok(CreateSnapshotRequest {
        recipe: to_json(&l.recipe)?,
        name: a.name.clone().or_else(|| l.dir_name.clone()),
        store: match a.store {
            StoreArg::Disk => Store::Disk,
            StoreArg::Memory => Store::Memory,
        },
        force: a.force,
        max_age_s: a.max_age.map(|d| d.as_secs()),
        locked: a.locked,
        lock: l.lock.as_ref().map(to_json).transpose()?,
        origin: Some(l.origin.clone()),
        inputs,
        wait_capacity_ms: a.wait_capacity.map_or(0, |d| d.as_millis()),
        fail_on_log: a.fail_on_log.clone(),
    })
}

fn to_json<T: serde::Serialize>(v: &T) -> Result<serde_json::Value> {
    serde_json::to_value(v).map_err(PropelError::internal)
}

/// Uploads the blobs the daemon lacks (`HEAD` first, so a rebuild uploads nothing).
/// Uploads the inputs the daemon lacks; `--json` shows only the daemon's own progress.
fn upload(c: &Client, local: &LocalInputs, sp: &mut Spinner<'_>, json: bool) -> Result<()> {
    let mut put = |u: &propel_core::resolve::uploads::Upload| -> Result<()> {
        if !json {
            sp.advance(
                "upload",
                &format!("{} ({})", u.what, crate::snapshots::human_bytes(u.bytes)),
            );
        }
        c.put_blob(&u.sha256.to_string(), &u.path, u.bytes)
    };
    let mut uploaded = false;
    for u in &local.uploads {
        if !c.has_blob(&u.sha256.to_string())? {
            put(u)?;
            uploaded = true;
        }
    }
    // After uploads, which may take long, every input is asked for again just before the
    // build: each one's prune grace starts now (one a prune took meanwhile goes up again).
    if uploaded {
        for u in &local.uploads {
            if !c.has_blob(&u.sha256.to_string())? {
                put(u)?;
            }
        }
    }
    Ok(())
}

/// How a build's finished phases line up: `✓ resolve  Paper 26.3 #273 …  0.8s`.
pub const LAYOUT: Layout = Layout { phase: 9, detail: 44 };

/// One line of the build's NDJSON stream: progress to the spinner, the result or the error
/// kept.
pub(crate) fn on_event(l: &str, sp: &mut Spinner<'_>, end: &mut Option<Result<Snapshot>>) -> Result<bool> {
    let ev: BuildEvent = serde_json::from_str(l)
        .map_err(|e| PropelError::Internal(format!("the daemon's build stream: {e}")))?;
    match ev {
        BuildEvent::Progress { phase, msg, .. } => {
            // A progress line without a message is a keepalive.
            if let Some(m) = msg {
                sp.advance(phase.as_str(), &m);
            }
            Ok(true)
        }
        BuildEvent::Result { snapshot } => {
            *end = Some(Ok(snapshot));
            Ok(false)
        }
        BuildEvent::Error { error } => {
            *end = Some(Err(PropelError::Reported(error)));
            Ok(false)
        }
    }
}

/// `propel-engine build` of a recipe already [`load`]ed (checked before the daemon is reached: on
/// Windows reaching it may start the distro).
pub fn build(
    c: &Client,
    a: &BuildArgs,
    loaded: Loaded,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let local = propel_core::resolve::uploads::local_inputs(
        &loaded.recipe,
        &loaded.dir,
        Some(&loaded.origin),
        &std::env::temp_dir(),
    )?;
    let mut sp = Spinner::new(o.ui, o.quiet, err).layout(LAYOUT);
    upload(c, &local, &mut sp, o.json)?;
    let req = request(a, &loaded, (!local.is_empty()).then(|| local.inputs.clone()))?;
    let mut end = None;
    let streamed = c.stream("POST", "/v1/snapshots", Some(&req), |l| {
        on_event(l, &mut sp, &mut end)
    });
    let s = streamed.and_then(|()| {
        end.unwrap_or_else(|| {
            Err(PropelError::DaemonUnreachable {
                host: c.target.to_string(),
                message: "the build stream ended without a result (did the daemon stop?)".into(),
            })
        })
    });
    let s = match s {
        Ok(s) => s,
        Err(e) => {
            // The phase it failed in stays on screen above the error.
            sp.fail_phase();
            return Err(e);
        }
    };
    sp.finish_phase(None);
    let took = sp.total();
    drop(sp);
    finish(&loaded, s, took, o, out, err)
}

/// Writes the lock the daemon resolved (when it changed) and prints the result.
pub fn finish(
    l: &Loaded,
    s: Snapshot,
    took: std::time::Duration,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let lock_written = match (&s.lock, s.lock_changed) {
        (Some(v), true) => {
            let lock: Lock = serde_json::from_value(v.clone())
                .map_err(|e| PropelError::Internal(format!("the daemon's lock: {e}")))?;
            if let Some(w) = write_lock(&l.lock_path, &lock)? {
                writeln!(err, "{} {w}", o.ui.err().warn("warning:")).map_err(PropelError::internal)?;
            }
            Some(l.lock_path.clone())
        }
        _ => None,
    };
    if o.json {
        return emit_json(out, &s);
    }
    let m: Manifest = serde_json::from_value(serde_json::Value::Object(s.manifest.clone()))
        .map_err(|e| PropelError::Internal(format!("the daemon's snapshot: {e}")))?;
    if o.quiet {
        return writeln!(out, "{}", m.id).map_err(PropelError::internal);
    }
    for line in summary(
        &m,
        s.cached,
        lock_written.as_deref(),
        took,
        o.style(),
        o.verbose > 0,
    ) {
        writeln!(out, "{line}").map_err(PropelError::internal)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
