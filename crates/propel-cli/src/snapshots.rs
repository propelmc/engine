//! `propel-engine snapshots ls|inspect|rm|prune|warm|push|pull`: clients of the daemon's
//! `/v1/snapshots` routes. `--json` prints the daemon's answer as it is.

use crate::cli::SnapshotsCmd;
use crate::client::{Client, seg};
use crate::ui::{self, Cell, Paint, Spinner, Style};
use crate::{Ctx, Out, emit_json, line};
use propel_core::assets::installed::InstalledAssets;
use propel_core::daemon::disk::in_short;
use propel_core::duration::HumanDuration;
use propel_core::layers;
use propel_core::manifest::{HotKind, Manifest, SnapshotState};
use propel_core::snapshots::{HotState, PruneReport, Row, WarmReport};
use propel_core::{PropelError, Result};
use propel_proto::api::{
    IneligibleKind, PruneRequest, PruneResponse, PullRequest, PushRequest, RemotePruneResponse, RemotePruned,
    Snapshot,
};
use serde_json::Value;

/// How long `push`, `pull` and `warm` may wait on the daemon: gigabytes over a slow link (or
/// read back from disk) outlast the plain request's 10 minutes ([`crate::client::CALL_TIMEOUT`]),
/// while a wedged daemon still fails the command in the end (Ctrl-C ends it at once).
pub const TRANSFER_BUDGET: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
use std::io::Write;

/// `backend`'s installed runtime assets, or how to get them.
pub fn installed_assets_for(ctx: &Ctx, backend: propel_proto::api::BackendId) -> Result<InstalledAssets> {
    let store = propel_core::assets::AssetStore::new(&ctx.propel_home);
    InstalledAssets::read_for(&store, backend).ok_or_else(|| PropelError::EnvUnsupported {
        message: format!(
            "no runtime assets under {} for the {} backend",
            store.runtime.display(),
            backend.title(),
        ),
        remedy: Some(setup_for(backend).into()),
    })
}

/// The command that installs `backend`'s runtime assets.
pub fn setup_for(backend: propel_proto::api::BackendId) -> &'static str {
    match backend {
        propel_proto::api::BackendId::Firecracker => "sudo propel-engine setup",
        propel_proto::api::BackendId::Gvisor => "sudo propel-engine setup --backend gvisor",
        propel_proto::api::BackendId::Hvf => "propel-engine setup",
    }
}

/// Bytes for humans: `512 MiB`, `1.3 GiB`.
pub fn human_bytes(b: u64) -> String {
    const MIB: f64 = (1 << 20) as f64;
    let mib = b as f64 / MIB;
    if mib >= 1024.0 {
        format!("{:.1} GiB", mib / 1024.0)
    } else if b >= 1 << 20 {
        format!("{mib:.0} MiB")
    } else {
        format!("{b} B")
    }
}

/// `paper 26.3 #273` → `Paper 26.3` (the build only with `verbose`).
pub fn server_label(server: &str, verbose: bool) -> String {
    if server.is_empty() {
        return "–".into();
    }
    let s = if verbose {
        server
    } else {
        server.split(" #").next().unwrap_or(server)
    };
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Where a snapshot's memory is: `hot/disk`, `hot`, `disk` (evicted, restorable from the disk
/// tier), with `/remote` when an object store holds it too (`remote` alone: restores page it in
/// lazily), `evicted` — or its state when it isn't ready.
pub fn tier(r: &Row) -> (String, Paint) {
    if r.state != SnapshotState::Ready.as_str() {
        return (r.state.clone(), Paint::Error);
    }
    if r.lost {
        return ("lost".into(), Paint::Error);
    }
    let disk = r.disk.as_ref().is_some_and(|d| d.as_str() == "ready");
    let remote = r.remote.as_ref().is_some_and(|d| d.as_str() == "ready");
    let mut parts = Vec::new();
    if r.hot == HotState::Present {
        parts.push("hot");
    }
    if disk {
        parts.push("disk");
    }
    if remote {
        parts.push("remote");
    }
    let paint = match (r.hot, disk) {
        (HotState::Present, _) => Paint::Ok,
        _ if !parts.is_empty() => Paint::Plain,
        _ => Paint::Warn,
    };
    if r.disk_error.is_some() {
        let hot = if parts.is_empty() {
            "evicted".into()
        } else {
            parts.join("/")
        };
        (format!("{hot} (disk failed)"), Paint::Warn)
    } else if parts.is_empty() {
        ("evicted".into(), paint)
    } else {
        (parts.join("/"), paint)
    }
}

/// The snapshot table: name (or short id), server, tier, size, how long ago it was last restored,
/// time to expiry. The full id, memory, eligibility and timestamps with `verbose`.
pub fn ls_lines(rows: &[Row], s: Style, verbose: bool, now: jiff::Timestamp) -> Vec<String> {
    if rows.is_empty() {
        return vec![format!(
            "No snapshots. {} makes one.",
            s.accent("propel-engine build")
        )];
    }
    let cells: Vec<Vec<Cell>> = rows
        .iter()
        .map(|r| {
            let (tier, paint) = tier(r);
            let size = match r.disk_bytes {
                Some(b) if r.disk_error.is_none() => human_bytes(b),
                _ if r.memory_mib > 0 => human_bytes(u64::from(r.memory_mib) << 20),
                _ => "–".into(),
            };
            // A daemon clock ahead of this one's gives no age: the time itself, then.
            let restored = match r.last_restored_at {
                None => Cell::new("–", Paint::Dim),
                Some(t) => match ui::ago(t, now).filter(|_| !verbose) {
                    Some(a) => Cell::new(format!("{a} ago"), Paint::Dim),
                    None => Cell::plain(ui::stamp(t)),
                },
            };
            let expires = if let Some(e) = &r.error {
                Cell::new(e, Paint::Error)
            } else if r.lost {
                Cell::new("was only in RAM", Paint::Warn)
            } else if r.state == SnapshotState::Ready.as_str() && !r.eligible {
                Cell::new(format!("stale ({})", r.ineligible.join(", ")), Paint::Warn)
            } else if verbose {
                Cell::plain(ui::stamp(r.expires_at))
            } else {
                let u = ui::until(r.expires_at, now);
                let p = if u == "expired" { Paint::Warn } else { Paint::Dim };
                Cell::new(u, p)
            };
            let base = r.base.as_ref().map(|_| "(base)");
            let id = crate::instances::short_id(&r.id);
            let name = match (&r.name, base) {
                (Some(name), _) => name.clone(),
                (None, Some(base)) => format!("{id} {base}"),
                (None, None) => id.to_owned(),
            };
            let mut v = Vec::new();
            if verbose {
                v.push(Cell::new(&r.id, Paint::Dim));
                v.push(Cell::new(
                    r.name.as_deref().or(base).unwrap_or("–"),
                    Paint::Strong,
                ));
            } else {
                v.push(Cell::new(name, Paint::Strong));
            }
            v.push(Cell::plain(server_label(&r.server, verbose)));
            v.push(Cell::new(tier, paint));
            v.push(Cell::plain(size));
            if verbose {
                v.push(Cell::plain(if r.memory_mib == 0 {
                    "–".to_owned()
                } else {
                    format!("{}M", r.memory_mib)
                }));
            }
            v.push(restored);
            v.push(expires);
            v
        })
        .collect();
    let header: &[&str] = if verbose {
        &[
            "ID", "NAME", "SERVER", "TIER", "SIZE", "MEM", "RESTORED", "EXPIRES",
        ]
    } else {
        &["NAME", "SERVER", "TIER", "SIZE", "RESTORED", "EXPIRES"]
    };
    let mut v = ui::table(s, header, &cells);
    v.extend(rows.iter().filter_map(|r| {
        let name = r
            .name
            .as_deref()
            .unwrap_or_else(|| crate::instances::short_id(&r.id));
        let why = r.disk_error.as_deref()?;
        Some(format!(
            "{} {name}: {}. Its copy on disk couldn't be written{}. Free some space if the disk is full; \
             `propel-engine snapshots prune` tries again",
            s.warn("!"),
            if verbose { why } else { in_short(why) },
            lost_when(r.hot_kind.as_ref(), cfg!(windows))
        ))
    }));
    v
}

/// When a snapshot goes whose only memory is a hot tier of `kind`, for a client on Windows or not.
fn lost_when(kind: Option<&HotKind>, windows: bool) -> &'static str {
    match kind {
        Some(HotKind::Disk) => "",
        _ if windows => {
            ", so it is lost when the `propel` distro stops, as it does by itself once nobody has used it for a while"
        }
        _ => ", so it is lost when the machine goes off",
    }
}

/// Why no player joined the server of `m` before the snapshot, though its recipe has one do so.
pub fn join_problem(m: &Manifest) -> Option<String> {
    propel_core::build::warmup_join::said(m).problem
}

/// How the plugins got into `m`, if there is something to say of that, and on further lines what may be
/// otherwise than after a start.
pub fn layers_lines(m: &Manifest) -> Vec<String> {
    if let Some(base) = layers::BaseOf::read(m) {
        return vec![format!("a base for builds, without {}", base.without.join(", "))];
    }
    let Some(l) = layers::layering(m) else {
        return Vec::new();
    };
    let how = match (&l.base, &l.detail) {
        (Some(base), _) if l.used => {
            let base = crate::instances::short_id(base);
            if l.late.is_empty() {
                format!("those of base {base}")
            } else {
                format!("{} loaded into base {base}", l.late.join(", "))
            }
        }
        (_, Some(why)) => format!("all started with the server: {why}"),
        _ => return Vec::new(),
    };
    std::iter::once(how).chain(late_problems(&l)).collect()
}

/// `l`'s problems, with what to do about the first one, where a build of this command's can do something.
pub fn late_problems(l: &propel_proto::api::Layering) -> Vec<String> {
    let mut all = l.problems.clone();
    if let Some(first) = all.first_mut().filter(|_| !l.unwaited.is_empty()) {
        first.push_str(": `build --force` does");
    }
    all
}

/// What `lost` means, for a person.
const LOST: &str = "lost: it was only in RAM when the machine went off";

/// `inspect`'s text. Host paths (hot file, images) only with `verbose`.
pub fn inspect_lines(s: &Snapshot<Manifest>, verbose: bool) -> Vec<String> {
    let m = &s.manifest;
    let mem = &m.artifacts.mem;
    let mut v = vec![format!(
        "{}{}  {}, {}",
        m.id,
        m.name.as_deref().map(|n| format!(" ({n})")).unwrap_or_default(),
        m.state,
        if s.eligible {
            "eligible"
        } else {
            "not eligible here"
        }
    )];
    let evicted = format!(
        "evicted: `propel-engine snapshots warm {}` restores it",
        m.name.as_deref().unwrap_or(&m.id)
    );
    let g = &m.guest.server;
    v.push(format!(
        "  server    {} {} #{} (protocol {})",
        g.kind, g.version, g.build, g.protocol
    ));
    v.push(format!(
        "  created   {}  ·  expires {}",
        m.created_at, m.expires_at
    ));
    v.push(format!(
        "  restored  {}",
        s.last_restored_at.as_deref().unwrap_or("never")
    ));
    v.push(format!(
        "  vm        {} MiB, {} vCPUs  ·  {} non-zero",
        m.fingerprint.memory_mib,
        m.fingerprint.vcpus,
        human_bytes(mem.nonzero_bytes)
    ));
    let lost = s
        .ineligible_reasons
        .iter()
        .any(|r| r.kind == IneligibleKind::MemoryLost);
    v.push(match &mem.tiers.hot {
        _ if lost => format!("  memory    {LOST}"),
        Some(h) => format!(
            "  hot       {}{} ({})",
            h.kind,
            if verbose {
                format!(" {}", h.path)
            } else {
                String::new()
            },
            // The daemon's view: the hot file is on its host.
            match s.hot_state.as_deref() {
                Some("present") => "present",
                _ => &*evicted,
            }
        ),
        None => "  hot       none".into(),
    });
    v.extend((!lost).then(|| match &mem.tiers.disk {
        Some(d) if d.failure().is_some() => {
            let why = d.failure().unwrap_or_default();
            format!(
                "  disk      {} · {}",
                d.state,
                if verbose { why } else { in_short(why) }
            )
        }
        Some(d) => format!(
            "  disk      {} · {} ({})",
            d.state,
            human_bytes(d.bytes),
            d.format
        ),
        None => "  disk      none (memory-only)".into(),
    }));
    if let Some(r) = &mem.tiers.remote {
        v.push(format!(
            "  remote    {} · {} at {}/{}{}",
            r.state,
            human_bytes(r.bytes),
            r.store,
            r.key_prefix,
            if r.public { " (public)" } else { "" }
        ));
    }
    v.push(format!("  recipe    {}", m.fingerprint.recipe_hash));
    for (i, l) in layers_lines(m).iter().enumerate() {
        v.push(format!("  {:<9} {l}", if i == 0 { "plugins" } else { "" }));
    }
    v.extend(join_problem(m).map(|p| format!("  {:<9} {p}", "join")));
    if verbose {
        for i in &m.artifacts.images {
            v.push(format!("  {:<9} {}", i.role.as_str(), i.path));
        }
    }
    let stats: Vec<String> = m
        .stats
        .iter()
        .filter_map(|(k, val)| Some(format!("{} {:.0} ms", k.strip_suffix("_ms")?, val.as_f64()?)))
        .collect();
    if !stats.is_empty() {
        v.push(format!("  timings   {}", stats.join(", ")));
    }
    for r in &s.ineligible_reasons {
        let fmt = |x: &Option<serde_json::Value>| x.as_ref().map_or("–".into(), ToString::to_string);
        v.push(format!(
            "  ✗ {} ({:?}): snapshot {}, host {}",
            r.field,
            r.kind,
            fmt(&r.snapshot),
            fmt(&r.host)
        ));
    }
    v
}

/// `push` / `pull`'s line: `✓ Pushed lp-demo → https://host/bucket/snapshots/…/snp_… (381 MiB)`.
pub fn remote_line(verb: &str, v: &Snapshot, s: Style) -> Option<String> {
    let m = &v.manifest;
    let id = m.get("id")?.as_str()?;
    let shown = m.get("name").and_then(Value::as_str).unwrap_or(id);
    let r = m.get("artifacts")?.get("mem")?.get("tiers")?.get("remote")?;
    let at = format!("{}/{}", r.get("store")?.as_str()?, r.get("key_prefix")?.as_str()?);
    let bytes = r.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let arrow = if verb == "Pulled" { "←" } else { "→" };
    let mut l = format!(
        "{} {verb} {} {arrow} {at} ({})",
        s.ok("✓"),
        s.strong(shown),
        human_bytes(bytes)
    );
    if !v.eligible {
        let fields: Vec<&str> = v.ineligible_reasons.iter().map(|r| r.field.as_str()).collect();
        l.push_str(&format!("; not eligible here ({})", fields.join(", ")));
    }
    Some(l)
}

/// `prune --remote`'s text.
pub fn remote_prune_lines(r: &RemotePruneResponse) -> Vec<String> {
    let verb = if r.dry_run { "Would remove" } else { "Removed" };
    let row = |p: &RemotePruned| {
        format!(
            "  {:<12} {} ({}){}",
            p.reason,
            p.key,
            human_bytes(p.bytes),
            p.detail.as_deref().map(|d| format!(": {d}")).unwrap_or_default()
        )
    };
    let mut v = vec![format!(
        "{verb} {} remote snapshot(s), {}; {} kept",
        r.removed.len(),
        human_bytes(r.freed_bytes),
        r.kept.len()
    )];
    v.extend(r.removed.iter().map(row));
    v.extend(r.kept.iter().map(|p| format!("  kept: {}", row(p).trim_start())));
    v
}

pub fn prune_lines(r: &PruneReport) -> Vec<String> {
    let verb = if r.dry_run { "Would remove" } else { "Removed" };
    let mut v: Vec<String> = r
        .removed
        .iter()
        .map(|p| {
            format!(
                "  {:<14} {} ({}){}",
                p.reason.as_str(),
                p.what,
                human_bytes(p.bytes),
                p.detail.as_deref().map(|d| format!(": {d}")).unwrap_or_default()
            )
        })
        .collect();
    v.insert(
        0,
        format!(
            "{verb} {} item(s), {}; {} snapshot(s) kept",
            r.removed.len(),
            human_bytes(r.freed_bytes),
            r.kept.len()
        ),
    );
    v.extend(r.warnings.iter().map(|w| format!("  warning: {w}")));
    v
}

/// `rm`'s text: one line per snapshot removed, the freed size (the request's total) once.
pub fn rm_lines(r: &PruneResponse, s: Style) -> Vec<String> {
    match r.removed.as_slice() {
        [] => Vec::new(),
        [one] => vec![format!(
            "{} Removed {} ({})",
            s.ok("✓"),
            s.strong(one),
            human_bytes(r.freed_bytes)
        )],
        many => many
            .iter()
            .map(|id| format!("{} Removed {}", s.ok("✓"), s.strong(id)))
            .chain([format!("  {} freed", human_bytes(r.freed_bytes))])
            .collect(),
    }
}

/// `warm`'s text: `✓ lp-demo  warmed  3 chunks → hugetlbfs  120 ms`. The hot file's path only
/// with `verbose`.
pub fn warm_line(shown: &str, r: &WarmReport, s: Style, verbose: bool) -> String {
    let warm = r
        .timings_ms
        .get("warm")
        .map(|ms| format!("  {}", s.ok(ui::ms(*ms))))
        .unwrap_or_default();
    let at = if verbose {
        format!(" {}", r.hot.path)
    } else {
        String::new()
    };
    let what = if r.rehydrated { "warmed" } else { "already hot" };
    let small = r.hot_reason.as_ref().map(|why| ui::in_small_pages(why, s));
    format!(
        "{} {}  {what}  {} chunks verified · {}{at}{warm}{}",
        s.ok("✓"),
        s.strong(shown),
        r.verified_chunks,
        r.hot.kind,
        small.map(|l| format!("\n{l}")).unwrap_or_default()
    )
}

/// The daemon's answer as `T` (the prune and warm reports are JSON objects on the wire).
fn parse<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| PropelError::Internal(format!("the daemon's answer: {e}")))
}

pub fn run(c: &Client, cmd: &SnapshotsCmd, o: Out, out: &mut dyn Write) -> Result<()> {
    match cmd {
        SnapshotsCmd::Ls { bases } => {
            let query = if *bases { "?bases=true" } else { "" };
            let v: Vec<Snapshot> = c.get(&format!("/v1/snapshots{query}"))?;
            if o.json {
                return emit_json(out, &v);
            }
            let rows: Vec<Row> = v.iter().map(Row::from_api).collect();
            ls_lines(&rows, o.style(), o.verbose > 0, jiff::Timestamp::now())
                .into_iter()
                .try_for_each(|l| line(out, l))
        }
        SnapshotsCmd::Inspect { snapshot } => {
            let v: Snapshot = c.get(&format!("/v1/snapshots/{}", seg(snapshot)))?;
            if o.json {
                return emit_json(out, &v);
            }
            let s: Snapshot<Manifest> = parse(serde_json::to_value(&v).map_err(PropelError::internal)?)?;
            inspect_lines(&s, o.verbose > 0)
                .into_iter()
                .try_for_each(|l| line(out, l))
        }
        // Refused (`in_use`) while live instances restore from it; `--force` kills them first.
        SnapshotsCmd::Rm { snapshot, force } => {
            let path = format!(
                "/v1/snapshots/{}{}",
                seg(snapshot),
                if *force { "?force=true" } else { "" }
            );
            let r: PruneResponse = c.call::<(), _>("DELETE", &path, None)?;
            if o.json {
                return emit_json(out, &r);
            }
            if o.quiet {
                return Ok(());
            }
            rm_lines(&r, o.style()).iter().try_for_each(|l| line(out, l))
        }
        SnapshotsCmd::Prune {
            keep_expired,
            keep_stale,
            expired: _,
            stale: _,
            keep_last,
            dry_run,
            verify,
            grace,
            remote,
        } => {
            let req = PruneRequest {
                keep_last: *keep_last,
                dry_run: *dry_run,
                verify: *verify,
                remote: *remote,
                grace_s: grace.map(HumanDuration::as_secs),
                ..PruneRequest::new(*keep_expired, *keep_stale)
            };
            let v: Value = c.call("POST", "/v1/snapshots/prune", Some(&req))?;
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return Ok(());
            }
            if *remote {
                return remote_prune_lines(&parse(v)?)
                    .into_iter()
                    .try_for_each(|l| line(out, l));
            }
            prune_lines(&parse(v)?).into_iter().try_for_each(|l| line(out, l))
        }
        SnapshotsCmd::Push { snapshot, drop_local } => {
            let mut sp = Spinner::transient(o.ui, o.quiet || o.json, crate::instances::SLOW);
            sp.set_phase(&format!("Pushing {snapshot}"), "uploading");
            let req = PushRequest {
                drop_local: *drop_local,
            };
            let v: Snapshot = c.patient(TRANSFER_BUDGET).call(
                "POST",
                &format!("/v1/snapshots/{}/push", seg(snapshot)),
                Some(&req),
            )?;
            sp.clear();
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return Ok(());
            }
            remote_line("Pushed", &v, o.style()).map_or(Ok(()), |l| line(out, l))
        }
        SnapshotsCmd::Pull {
            remote,
            chunks,
            trust_publisher,
        } => {
            let mut sp = Spinner::transient(o.ui, o.quiet || o.json, crate::instances::SLOW);
            sp.set_phase(
                &format!("Pulling {remote}"),
                if *chunks {
                    "downloading"
                } else {
                    "fetching the index"
                },
            );
            let req = PullRequest {
                remote: remote.clone(),
                chunks: *chunks,
                trust_publisher: *trust_publisher,
            };
            let v: Snapshot = c
                .patient(TRANSFER_BUDGET)
                .call("POST", "/v1/snapshots/pull", Some(&req))?;
            sp.clear();
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return Ok(());
            }
            remote_line("Pulled", &v, o.style()).map_or(Ok(()), |l| line(out, l))
        }
        SnapshotsCmd::Warm { snapshot } => {
            // Verifying and rehydrating gigabytes takes seconds.
            let mut sp = Spinner::transient(o.ui, o.quiet || o.json, crate::instances::SLOW);
            sp.set_phase(&format!("Warming {snapshot}"), "verifying chunks");
            let v: Value = c.patient(TRANSFER_BUDGET).call::<(), _>(
                "POST",
                &format!("/v1/snapshots/{}/warm", seg(snapshot)),
                None,
            )?;
            sp.clear();
            if o.json {
                return emit_json(out, &v);
            }
            if o.quiet {
                return Ok(());
            }
            line(out, warm_line(snapshot, &parse(v)?, o.style(), o.verbose > 0))
        }
    }
}

#[cfg(test)]
mod tests;
