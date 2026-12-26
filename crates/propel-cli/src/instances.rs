//! `propel-engine spawn | reset | snap | metadata set | ls | kill | exec | logs | hibernate | wake`
//! and `ping <INSTANCE>` (spec §5.1, §6.4): thin clients of the daemon's `/v1/instances` routes.
//! The daemon resolves instance and snapshot arguments, holds every instance and does the retries;
//! these commands render what it answers.
//!
//! An instance argument left out means the only running instance ([`pick`]); with none or
//! several running, the error says which names there are.

use crate::cli::{
    ClockFromArg, ExecArgs, HibernateArgs, KillArgs, LogsArgs, LsArgs, ResetArgs, SnapArgs, SpawnArgs,
    WaitArg, WakeArgs,
};
use crate::client::{Client, Target, seg};
use crate::logfilter::NoiseFilter;
use crate::ui::{self, Cell, Paint, Spinner, Style};
use crate::{Out, emit_json, hinted, line};
use propel_core::durable::COLD_BOOT_READY;
use propel_core::duration::HumanDuration;
use propel_core::{PropelError, Result};
use propel_proto::ErrorCode;
use propel_proto::api::{
    CheckpointHot, CheckpointMemory, CheckpointRequest, CheckpointResponse, ClockFrom, CreateInstanceRequest,
    DEFAULT_WAKE_HOLD_MS, DeleteInstanceResponse, DumpStaging, ExecRequest, ExecResponse, Health,
    HibernateEvent, HibernatePlayers, HibernateRequest, Instance, InstanceState, LogEvent, MemoryInfo,
    MetadataVersion, ResetRequest, ShellExecResponse, Snapshot, WaitMode, WakePolicy, WakeRequest,
};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

/// How long a spawn or reset may take before a spinner appears (a restore is ~70 ms; a wake of
/// the WSL2 distro, a disk-tier rehydration or a `--rebuild-stale` takes seconds).
pub const SLOW: Duration = Duration::from_millis(400);

fn ms(v: Option<f64>) -> String {
    v.map_or_else(|| "–".to_owned(), |v| format!("{v:.1} ms"))
}

/// Where players connect: the game port, or, while it sleeps, its wake-on-join gateway.
fn address(i: &Instance) -> &str {
    i.ports
        .first()
        .and_then(|p| p.host.as_deref())
        .or_else(|| i.wake.as_ref().and_then(|w| w.gateway.as_deref()))
        .unwrap_or("–")
}

fn is_live(i: &Instance) -> bool {
    matches!(
        i.state,
        InstanceState::Ready | InstanceState::Starting | InstanceState::Waking | InstanceState::Hibernating
    )
}

/// What a human calls an instance: its name, else its id.
pub fn handle(i: &Instance) -> &str {
    i.name.as_deref().unwrap_or(&i.id)
}

/// A snapshot id cut to what reads as one (`snp_01JF7Q3XKZ8T`).
pub fn short_id(id: &str) -> &str {
    id.get(..16).unwrap_or(id)
}

/// The snapshot an instance restores from, as a human names it.
fn snapshot_label(i: &Instance) -> &str {
    i.snapshot_name
        .as_deref()
        .unwrap_or_else(|| short_id(&i.snapshot))
}

fn state_paint(s: InstanceState) -> Paint {
    match s {
        InstanceState::Ready => Paint::Ok,
        InstanceState::Starting
        | InstanceState::Waking
        | InstanceState::Hibernating
        | InstanceState::Stopped => Paint::Warn,
        InstanceState::Asleep => Paint::Dim,
        _ => Paint::Error,
    }
}

/// The volume an instance writes, as a human names it.
fn volume_label(i: &Instance) -> &str {
    i.volume_name
        .as_deref()
        .or(i.volume.as_deref())
        .map_or("–", |v| v.get(..16).unwrap_or(v))
}

/// The instance table. The id and memory backing (a VMM internal) only with `verbose`; the
/// VOLUME column once any instance has one.
pub fn ls_lines(v: &[Instance], s: Style, verbose: bool, now: jiff::Timestamp) -> Vec<String> {
    if v.is_empty() {
        return vec![format!(
            "No instances. {} restores one.",
            s.accent("propel-engine spawn")
        )];
    }
    let volumes = v.iter().any(|i| i.volume.is_some());
    let rows: Vec<Vec<Cell>> = v
        .iter()
        .map(|i| {
            let uptime = if is_live(i) {
                ui::since(&i.created_at, now)
            } else {
                "–".to_owned()
            };
            let mut r = Vec::new();
            if verbose {
                r.push(Cell::new(&i.id, Paint::Dim));
                r.push(Cell::new(i.name.as_deref().unwrap_or("–"), Paint::Strong));
            } else {
                r.push(Cell::new(handle(i), Paint::Strong));
            }
            r.push(Cell::new(i.state.as_str(), state_paint(i.state)));
            if verbose {
                r.push(Cell::plain(i.memory_backing.as_str()));
            }
            r.push(Cell::new(address(i), Paint::Accent));
            r.push(Cell::plain(if verbose {
                i.snapshot.as_str()
            } else {
                snapshot_label(i)
            }));
            if volumes {
                r.push(Cell::plain(if verbose {
                    i.volume.as_deref().unwrap_or("–")
                } else {
                    volume_label(i)
                }));
            }
            r.push(Cell::new(uptime, Paint::Dim));
            r
        })
        .collect();
    let mut header: Vec<&str> = if verbose {
        vec!["ID", "NAME", "STATE", "BACKING", "ADDRESS", "SNAPSHOT", "UPTIME"]
    } else {
        vec!["NAME", "STATE", "ADDRESS", "SNAPSHOT", "UPTIME"]
    };
    if volumes {
        header.insert(header.len() - 1, "VOLUME");
    }
    ui::table(s, &header, &rows)
}

/// The players that the reset (or snap) before `i` cut off, and why.
fn cut_off(s: Style, i: &Instance) -> Option<String> {
    let c = i.cut_off.as_ref()?;
    let players = if c.players == 1 { "player" } else { "players" };
    Some(format!(
        "  {} {}",
        s.warn(format!("{} {players} cut off:", c.players)),
        c.why
    ))
}

/// Spawned (or reset: `reset` is what became of them) instances for humans: one aligned row each — name,
/// address, time to ready — then extra ports and clock offsets; the restore breakdown, backing,
/// slot and full id with `verbose`.
pub fn spawned_lines(v: &[Instance], s: Style, verbose: bool, reset: Option<&str>) -> Vec<String> {
    let wn = v.iter().map(|i| ui::cols(handle(i))).max().unwrap_or(0);
    let wa = v.iter().map(|i| ui::cols(address(i))).max().unwrap_or(0);
    let mut out = Vec::new();
    for i in v {
        let t = &i.timings_ms;
        let mark = if reset.is_some() {
            s.accent("⟳")
        } else {
            s.ok("✓")
        };
        let mut row = format!(
            "{mark} {}   {}",
            s.pad(Paint::Strong, handle(i), wn),
            s.pad(Paint::Accent, address(i), wa)
        );
        if i.state == InstanceState::Starting {
            row.push_str(&format!("   {}", s.warn("starting")));
        } else if let Some(ms) = t.api_to_ready {
            row.push_str(&format!("   {}", s.ok(ui::ms(ms))));
        }
        if let Some(w) = t.warm.filter(|_| !verbose) {
            // Its hot tier had to be made first: re-warmed from the disk tier (evicted), or
            // copied onto the backing's filesystem.
            row.push_str(&format!(
                "   {}",
                s.dim(format!("memory warmed in {}", ui::ms(w)))
            ));
        }
        if let Some(what) = reset {
            row.push_str(&format!("   {}", s.dim(what)));
            if let Some(n @ 1..) = i.transferred {
                let players = if n == 1 { "player" } else { "players" };
                row.push_str(&s.dim(format!(" · {n} {players} transferred")));
            }
        }
        out.push(row.trim_end().to_owned());
        out.extend(cut_off(s, i));
        for p in i.ports.iter().skip(1) {
            out.push(format!(
                "  {} {} → {}",
                s.dim("port"),
                p.guest,
                s.accent(p.host.as_deref().unwrap_or("–"))
            ));
        }
        if let Some(c) = &i.clock
            && c.from == ClockFrom::Snapshot
        {
            out.push(s.dim(format!(
                "  clock from the snapshot's time, {} behind",
                HumanDuration::from_secs(c.offset_ms.min(0).unsigned_abs() / 1000)
            )));
        } else if let Some(c) = &i.clock
            && c.offset_ms != 0
        {
            out.push(s.dim(format!(
                "  clock {:+} ms ({} step{}, {:+} ms from target)",
                c.offset_ms,
                c.steps,
                if c.steps == 1 { "" } else { "s" },
                c.guest_wall_delta_ms
            )));
        }
        if let Some(why) = &i.cold_boot_reason {
            out.push(format!(
                "  {} {}",
                s.warn("started from its saved world, not from its memory:"),
                s.dim(why)
            ));
        }
        // Once for all of a spawn's, which are of the same.
        if let Some(why) = &i.older_snapshot_reason
            && i.id == v[0].id
        {
            out.push(format!(
                "  {} {}",
                s.warn("started from an older snapshot:"),
                s.dim(why)
            ));
        }
        if let Some(why) = &i.memory_backing_reason {
            out.push(ui::in_small_pages(why, s));
        }
        if verbose {
            out.push(s.dim(format!(
                "  {} · {} · slot {} · load→SLP {} · load {} · step {} · api→ready {}{}",
                i.id,
                i.memory_backing,
                i.slot.map_or_else(|| "–".to_owned(), |s| s.to_string()),
                ms(t.load_to_slp),
                ms(t.load),
                ms(t.step),
                ms(t.api_to_ready),
                t.warm.map(|w| format!(" · warm {w:.0} ms")).unwrap_or_default()
                    + &t.drain.map(|d| format!(" · drain {d:.0} ms")).unwrap_or_default()
            )));
        }
    }
    out
}

/// What to do next with what was spawned. One instance that is the only one running needs no
/// name in the commands (`sole`); otherwise they name it.
pub fn hint(v: &[Instance], sole: bool, s: Style) -> Option<String> {
    match v {
        [] => None,
        // A volume-backed instance is never reset (its world lives on): it hibernates.
        [one] if one.volume.is_some() => {
            let h = if sole {
                String::new()
            } else {
                format!(" {}", handle(one))
            };
            Some(s.hints(&[
                ("logs", &format!("propel-engine logs -f{h}")),
                ("sleep", &format!("propel-engine hibernate{h}")),
                ("stop", &format!("propel-engine kill{h}")),
            ]))
        }
        [_] if sole => Some(s.hints(&[
            ("logs", "propel-engine logs -f"),
            ("reset", "propel-engine reset"),
            ("stop", "propel-engine kill"),
        ])),
        [one] => {
            let h = handle(one);
            Some(s.hints(&[
                ("logs", &format!("propel-engine logs -f {h}")),
                ("reset", &format!("propel-engine reset {h}")),
                ("stop", &format!("propel-engine kill {h}")),
            ]))
        }
        many => Some(s.hints(&[
            ("list", "propel-engine ls"),
            (
                "stop",
                &format!("propel-engine kill --snapshot {}", snapshot_label(&many[0])),
            ),
        ])),
    }
}

/// Instances as this client may use them: `direct` addresses inside the WSL2 distro are dropped
/// (spec §5.6); `host` works unchanged.
pub fn for_client(c: &Client, mut v: Vec<Instance>) -> Vec<Instance> {
    if c.bridged {
        for p in v.iter_mut().flat_map(|i| i.ports.iter_mut()) {
            p.direct = None;
        }
    }
    v
}

/// The snapshot `spawn` restores when none is named, from `<dir>/propel.toml`: its `name`, else
/// the name its directory gives (what `propel-engine build` names it). `None` without a recipe
/// there (the daemon's only snapshot is used then).
pub fn default_snapshot(dir: &Path) -> Result<Option<String>> {
    let path = dir.join(propel_core::recipe::RECIPE_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PropelError::io("read", &path, e)),
    };
    let r = propel_core::recipe::Recipe::from_toml(&text, Some(&path.display().to_string()))?;
    match r.name {
        Some(n) => Ok(Some(n)),
        None => crate::build::dir_name(dir).map(Some).ok_or_else(|| {
            PropelError::InvalidArgument(format!(
                "{} has no `name` and its directory gives none: pass the snapshot",
                path.display()
            ))
        }),
    }
}

/// The only snapshot the daemon can spawn (ready and eligible), for `spawn` without a snapshot
/// or recipe.
pub fn only_snapshot(c: &Client) -> Result<String> {
    let all: Vec<Snapshot> = c.get("/v1/snapshots")?;
    let field = |x: &Snapshot, k: &str| x.manifest.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut labels: Vec<String> = Vec::new();
    // A hibernate snapshot is its instance's to wake, never one to spawn.
    for s in all.iter().filter(|s| {
        s.eligible
            && field(s, "state").as_deref() == Some("ready")
            && field(s, "lifecycle").as_deref() != Some("durable")
    }) {
        // Every snapshot of a name is one choice: spawning by name takes the one that was built last.
        if let Some(l) = field(s, "name").or_else(|| field(s, "id"))
            && !labels.contains(&l)
        {
            labels.push(l);
        }
    }
    match labels.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(hinted(
            ErrorCode::NotFound,
            "no snapshot to spawn here (and no propel.toml in this directory)",
            "propel-engine init && propel-engine build",
            json!({"kind": "snapshot"}),
        )),
        many => Err(hinted(
            ErrorCode::InvalidArgument,
            format!("{} snapshots could be spawned: {}", many.len(), many.join(", ")),
            "propel-engine spawn <name>",
            json!({"snapshots": many}),
        )),
    }
}

/// The spawn request a command line asks for.
pub fn spawn_request(a: &SpawnArgs, snapshot: String) -> Result<CreateInstanceRequest> {
    let wake = if a.no_wake_on_join {
        Some(WakePolicy {
            on_join: false,
            ..WakePolicy::default()
        })
    } else if a.known_players.is_some() || a.wake_hold.is_some() {
        Some(WakePolicy {
            known_players: a.known_players.as_deref().map(known_players).transpose()?,
            hold_ms: a.wake_hold.map_or(DEFAULT_WAKE_HOLD_MS, |d| d.as_millis()),
            ..WakePolicy::default()
        })
    } else {
        None
    };
    Ok(CreateInstanceRequest {
        name: a.name.clone(),
        count: a.count,
        clock_offset_ms: a.clock_offset.map_or(0, |d| d.as_millis()),
        clock_from: match a.clock_from {
            ClockFromArg::Host => ClockFrom::Host,
            ClockFromArg::Snapshot => ClockFrom::Snapshot,
        },
        wait: match a.wait {
            WaitArg::Ready => WaitMode::Ready,
            WaitArg::None => WaitMode::None,
        },
        timeout_ms: a.timeout.as_millis().max(1),
        wait_capacity_ms: a.wait_capacity.map_or(0, |d| d.as_millis()),
        rebuild_stale: a.rebuild_stale,
        replace: a.replace,
        inject_entropy: !a.no_inject_entropy,
        auto_name: a.name.is_none(),
        volume: a.volume.clone(),
        wake,
        metadata: a.metadata.as_deref().map(parse_metadata).transpose()?,
        owner: a.owner.clone(),
        ..CreateInstanceRequest::new(snapshot)
    })
}

/// `--known-players FILE`: one name per line; blank lines and `#` comments skipped. The daemon
/// checks the names. A file with none is refused: it would let no login wake the instance.
pub fn known_players(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| PropelError::InvalidArgument(format!("--known-players {}: {e}", path.display())))?;
    let names: Vec<String> = text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    if names.is_empty() {
        return Err(PropelError::InvalidArgument(format!(
            "--known-players {} lists no player: no login could wake the instance (leave the flag \
             out to let any login wake it)",
            path.display()
        )));
    }
    Ok(names)
}

/// What a volume adds to a spawn's wait, before the cold boot: creating it (a copy of the world).
pub const VOLUME_BUDGET: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How long a cold boot may take whose server gets `ready` to answer: longer on a host whose free memory is in
/// small pieces, here as long as one of 8 GiB can get. Nothing here says how much memory it has.
fn cold_boot_budget(ready: Duration) -> Duration {
    let worst = propel_core::backing::Shortage::worst(8 << 30);
    // It is held first, then its time to answer begins.
    worst.longer() + worst.allow(ready)
}

/// How long a stale snapshot's rebuild (`--rebuild-stale`) may add to a spawn: a bake and a
/// snapshot, downloads included.
pub const REBUILD_BUDGET: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How long the daemon may take to answer spawn request `r`: every restore's ready timeout (in
/// turn, the worst case), the capacity wait, and a rebuild when one is allowed.
pub fn spawn_budget(r: &CreateInstanceRequest) -> std::time::Duration {
    let ms = r
        .timeout_ms
        .saturating_mul(u64::from(r.count))
        .saturating_add(r.wait_capacity_ms);
    let mut d = std::time::Duration::from_millis(ms);
    if r.rebuild_stale {
        d = d.saturating_add(REBUILD_BUDGET);
    }
    if r.volume.is_some() {
        d = d.saturating_add(VOLUME_BUDGET + cold_boot_budget(COLD_BOOT_READY));
    }
    d
}

fn bad_answer(e: serde_json::Error) -> PropelError {
    PropelError::Internal(format!("the daemon's answer: {e}"))
}

/// What `spawn` checks before the daemon is reached (on Windows, reaching it may start the distro): the
/// name, and the snapshot — the argument, else `<dir>/propel.toml`'s; `None` asks the daemon.
pub fn spawn_plan(a: &SpawnArgs, dir: &Path) -> Result<Option<String>> {
    if let Some(n) = &a.name {
        propel_core::build::check_name(n)?;
    }
    match &a.snapshot {
        Some(s) => Ok(Some(s.clone())),
        None => default_snapshot(dir),
    }
}

/// The count of running instances, when the daemon says (for the next-step hint).
fn live_count(c: &Client) -> Option<usize> {
    list(c, false)
        .ok()
        .map(|v| v.iter().filter(|i| is_live(i)).count())
}

fn emit_spawned(
    c: &Client,
    v: &[Instance],
    many: bool,
    reset: Option<&str>,
    o: Out,
    out: &mut dyn Write,
) -> Result<()> {
    if o.json {
        return if many {
            emit_json(out, &v)
        } else {
            emit_json(out, &v[0])
        };
    }
    if o.quiet {
        return v.iter().try_for_each(|i| line(out, &i.id));
    }
    let s = o.style();
    let next = if reset.is_some() {
        None
    } else {
        hint(v, v.len() == 1 && live_count(c) == Some(1), s)
    };
    spawned_lines(v, s, o.verbose > 0, reset)
        .into_iter()
        .chain(next)
        .try_for_each(|l| line(out, l))
}

pub fn spawn(c: &Client, a: &SpawnArgs, snapshot: Option<String>, o: Out, out: &mut dyn Write) -> Result<()> {
    let explicit = snapshot.is_some();
    let snapshot = match snapshot {
        Some(s) => s,
        // Re-attaching a volume needs no snapshot: the daemon says when a new one does.
        None if a.volume.is_some() => only_snapshot(c).unwrap_or_default(),
        None => only_snapshot(c)?,
    };
    let req = spawn_request(a, snapshot)?;
    // Whether the volume exists yet, when it will be said: a new one is a new world (a
    // mistyped name would otherwise start an empty world silently).
    let volume = req.volume.as_deref().filter(|_| !(o.quiet || o.json)).map(|v| {
        match c.get::<propel_proto::api::Volume>(&format!("/v1/volumes/{}", seg(v))) {
            Ok(_) if explicit => VolumeIs::ThereSnapshotUnused,
            Ok(_) => VolumeIs::There,
            Err(e) if e.code() == ErrorCode::NotFound => VolumeIs::New,
            Err(_) => VolumeIs::Unknown,
        }
    });
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json, SLOW);
    let what = match &req.volume {
        Some(v) => format!("volume {v}"),
        None if req.count > 1 => format!("{} × {}", req.snapshot, req.count),
        None => req.snapshot.clone(),
    };
    // An evicted hot tier is re-warmed from its disk tier first: said, as it takes seconds. (A
    // remote-only snapshot pages in lazily instead: nothing to warm.)
    let cold = req.volume.is_none()
        && !o.quiet
        && !o.json
        && c.get::<Snapshot>(&format!("/v1/snapshots/{}", seg(&req.snapshot)))
            .is_ok_and(|x| {
                x.hot_state.as_deref() == Some("missing")
                    && x.manifest
                        .get("artifacts")
                        .and_then(|a| a.pointer("/mem/tiers/disk/state"))
                        .and_then(Value::as_str)
                        == Some("ready")
            });
    sp.set_phase(
        &format!("Spawning {what}"),
        if cold {
            "warming its memory from disk first"
        } else if req.rebuild_stale {
            "rebuilds it first if it is stale"
        } else if req.volume.is_some() {
            "restores its last hibernate, or boots the world"
        } else {
            ""
        },
    );
    let v: Value = c
        .patient(spawn_budget(&req))
        .call("POST", "/v1/instances", Some(&req))?;
    sp.clear();
    let many = v.is_array();
    let v: Vec<Instance> = if many {
        serde_json::from_value(v)
    } else {
        serde_json::from_value(v).map(|i| vec![i])
    }
    .map_err(bad_answer)?;
    if let (Some(name), Some(is)) = (&req.volume, volume) {
        let s = o.style();
        match is {
            VolumeIs::New => line(
                out,
                format!(
                    "{} Created volume {} from {} (a new world)",
                    s.ok("✓"),
                    s.strong(name),
                    req.snapshot
                ),
            )?,
            VolumeIs::ThereSnapshotUnused => line(
                out,
                s.dim(format!(
                    "  volume {name} already exists: its own world is used, not {}'s",
                    req.snapshot
                )),
            )?,
            VolumeIs::There | VolumeIs::Unknown => {}
        }
    }
    emit_spawned(c, &for_client(c, v), many, None, o, out)
}

/// Whether a spawn's volume existed before it (and whether a snapshot was named for nothing).
#[derive(Debug, Clone, Copy)]
enum VolumeIs {
    There,
    ThereSnapshotUnused,
    New,
    Unknown,
}

/// Live instances (and the exited ones with `all`).
fn list(c: &Client, all: bool) -> Result<Vec<Instance>> {
    c.get(if all {
        "/v1/instances?all=true"
    } else {
        "/v1/instances"
    })
}

/// The snapshot ids argument `s` (an id, a unique id prefix or a name) stands for: every
/// snapshot of a name, not only the newest.
fn snapshot_ids(c: &Client, s: &str) -> Result<Vec<String>> {
    let all: Vec<Snapshot> = c.get("/v1/snapshots")?;
    let field = |x: &Snapshot, k: &str| x.manifest.get(k).and_then(Value::as_str).map(str::to_owned);
    let ids: Vec<String> = all
        .iter()
        .filter(|x| field(x, "id").as_deref() == Some(s) || field(x, "name").as_deref() == Some(s))
        .filter_map(|x| field(x, "id"))
        .collect();
    if !ids.is_empty() {
        return Ok(ids);
    }
    // An id prefix: the daemon resolves it (ambiguity and all).
    let one: Snapshot = c.get(&format!("/v1/snapshots/{}", seg(s)))?;
    Ok(field(&one, "id").into_iter().collect())
}

pub fn ls(c: &Client, a: &LsArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let mut v = for_client(c, list(c, a.all)?);
    if let Some(s) = &a.snapshot {
        let ids = snapshot_ids(c, s)?;
        v.retain(|i| ids.contains(&i.snapshot));
    }
    emit_ls(&v, o, out)?;
    if !o.json
        && !o.quiet
        && let Ok(h) = c.get::<Health>("/v1/health")
        && let Some(m) = h.memory.filter(|m| m.short)
    {
        line(
            out,
            format!("{} {}", o.style().warn("warning:"), nearly_out_of_memory(&m)),
        )?;
    }
    Ok(())
}

/// What `ls` says while the machine is nearly out of memory.
fn nearly_out_of_memory(m: &MemoryInfo) -> String {
    let left = m.available_mib.unwrap_or_default();
    format!(
        "this machine is nearly out of memory ({left} MiB available): stop a server, or the kernel may end one"
    )
}

/// What `ls` prints for `v` (also with the WSL2 distro asleep, where `v` is empty).
pub fn emit_ls(v: &[Instance], o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, &v);
    }
    if o.quiet {
        // One id per line, for scripts (`propel-engine kill $(propel-engine ls -q)`).
        return v.iter().try_for_each(|i| line(out, &i.id));
    }
    ls_lines(v, o.style(), o.verbose > 0, jiff::Timestamp::now())
        .into_iter()
        .try_for_each(|l| line(out, l))
}

/// `name` can't be found because the WSL2 distro sleeps: no instance runs in a stopped one.
pub fn asleep_not_found(kind: &str, name: &str) -> PropelError {
    PropelError::NotFound {
        kind: kind.into(),
        id: format!("{name} ({} is asleep, so no instance runs)", crate::wsl::DISTRO),
    }
}

/// `kill` with the WSL2 distro asleep, answered without waking it: nothing runs, so
/// nothing to kill; a named instance is `not_found` unless `--ignore-missing`.
pub fn kill_asleep(a: &KillArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    if !a.ignore_missing
        && let Some(name) = a.instances.first()
    {
        return Err(asleep_not_found("instance", name));
    }
    if o.json {
        emit_json(out, &Vec::<DeleteInstanceResponse>::new())
    } else if o.quiet {
        Ok(())
    } else {
        line(out, "No running instances.")
    }
}

/// The only running instance, for a command run without an instance argument. `usage` is the
/// command with a `<name>` placeholder, for the hint when several run.
pub fn sole<'a>(v: &'a [Instance], usage: &str) -> Result<&'a Instance> {
    let live: Vec<&Instance> = v.iter().filter(|i| is_live(i)).collect();
    match live.as_slice() {
        [one] => Ok(one),
        [] => Err(hinted(
            ErrorCode::NotFound,
            "no running instance",
            "propel-engine spawn",
            json!({"kind": "instance"}),
        )),
        many => {
            let names: Vec<&str> = many.iter().map(|i| handle(i)).collect();
            Err(hinted(
                ErrorCode::InvalidArgument,
                format!(
                    "{} instances are running: {}; name one",
                    many.len(),
                    names.join(", ")
                ),
                usage,
                json!({"instances": names}),
            ))
        }
    }
}

/// The instance argument to send: `arg`, else the only running instance's name (or id).
pub fn pick(c: &Client, arg: Option<&str>, usage: &str) -> Result<String> {
    match arg {
        Some(a) => Ok(a.to_owned()),
        None => Ok(handle(sole(&list(c, false)?, usage)?).to_owned()),
    }
}

pub fn reset(c: &Client, a: &ResetArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let target = pick(c, a.instance.as_deref(), "propel-engine reset <name>")?;
    let req = ResetRequest {
        snapshot: a.snapshot.clone(),
        timeout_ms: a.timeout.as_millis().max(1),
        wait_capacity_ms: a.wait_capacity.map(|d| d.as_millis()),
    };
    // The wait for room, then the start.
    let wait = req.wait_capacity_ms.unwrap_or(req.timeout_ms);
    let budget = std::time::Duration::from_millis(req.timeout_ms.saturating_add(wait));
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json, SLOW);
    sp.set_phase(&format!("Resetting {target}"), "");
    let i: Instance = c.patient(budget).call(
        "POST",
        &format!("/v1/instances/{}/reset", seg(&target)),
        Some(&req),
    )?;
    sp.clear();
    let what = match &a.snapshot {
        Some(_) => format!("now {}", i.snapshot_name.as_deref().unwrap_or(&i.snapshot)),
        None => "rolled back".to_owned(),
    };
    emit_spawned(c, &for_client(c, vec![i]), false, Some(&what), o, out)
}

/// `--metadata` and `metadata set`'s value: inline JSON, or `@FILE` (`@-`: stdin). The daemon
/// checks its size.
pub fn parse_metadata(arg: &str) -> Result<Value> {
    let (text, from) = match arg.strip_prefix('@') {
        Some("-") => (read_metadata(std::io::stdin(), "stdin")?, "stdin".to_owned()),
        Some(path) => {
            let f = std::fs::File::open(path)
                .map_err(|e| PropelError::InvalidArgument(format!("reading metadata from {path}: {e}")))?;
            (read_metadata(f, path)?, path.to_owned())
        }
        None => (arg.to_owned(), "the argument".to_owned()),
    };
    serde_json::from_str(&text)
        .map_err(|e| PropelError::InvalidArgument(format!("metadata in {from} is not JSON: {e}")))
}

/// The most a metadata file or stdin may hold: room for a pretty-printed document whose compact
/// form fits the daemon's 64 KiB, never an unbounded read (`@/dev/zero`).
const METADATA_READ_MAX: usize = 16 * propel_proto::mds::MAX_METADATA_BYTES;

/// Reads metadata text from `r` (`from` names it), at most [`METADATA_READ_MAX`] bytes.
fn read_metadata(r: impl std::io::Read, from: &str) -> Result<String> {
    let mut s = String::new();
    std::io::Read::read_to_string(&mut r.take(METADATA_READ_MAX as u64 + 1), &mut s)
        .map_err(|e| PropelError::InvalidArgument(format!("reading metadata from {from}: {e}")))?;
    if s.len() > METADATA_READ_MAX {
        return Err(PropelError::InvalidArgument(format!(
            "metadata in {from} is over {} KiB",
            METADATA_READ_MAX >> 10
        )));
    }
    Ok(s)
}

/// `metadata set [INSTANCE] JSON|@FILE`: clap gives one or two values.
pub fn metadata_args(args: &[String]) -> Result<(Option<&str>, Value)> {
    match args {
        [v] => Ok((None, parse_metadata(v)?)),
        [i, v] => Ok((Some(i), parse_metadata(v)?)),
        _ => Err(PropelError::InvalidArgument(
            "usage: propel-engine metadata set [INSTANCE] JSON|@FILE".into(),
        )),
    }
}

pub fn set_metadata(
    c: &Client,
    arg: Option<&str>,
    metadata: Value,
    o: Out,
    out: &mut dyn Write,
) -> Result<()> {
    let target = pick(c, arg, "propel-engine metadata set <name> JSON")?;
    let v: MetadataVersion = c.call(
        "PUT",
        &format!("/v1/instances/{}/metadata", seg(&target)),
        Some(&metadata),
    )?;
    if o.json {
        return emit_json(out, &v);
    }
    if o.quiet {
        return line(out, v.version.to_string());
    }
    let s = o.style();
    line(
        out,
        format!(
            "{} {}   {}",
            s.ok("✓"),
            s.strong(&target),
            s.dim(format!("metadata version {}", v.version))
        ),
    )
}

/// What a checkpoint that didn't fit the fast way did instead (why its blink was longer, and what
/// its parent's next restore costs); nothing for the fast one.
fn short_of_memory(m: CheckpointMemory) -> Option<&'static str> {
    Some(match (m.hot, m.staging) {
        (CheckpointHot::Fresh, DumpStaging::Ram) => return None,
        (CheckpointHot::Fresh, DumpStaging::Disk) => "short of memory: staged on disk",
        (CheckpointHot::Parent, DumpStaging::Ram) => {
            "short of memory: took over its parent snapshot's hot tier, which re-warms from disk when next used"
        }
        (CheckpointHot::Parent, DumpStaging::Disk) => {
            "short of memory: staged on disk, and took over its parent snapshot's hot tier, which re-warms \
             from disk when next used"
        }
    })
}

/// What `snap` printed: the snapshot, the instance that carries on, and the forks.
pub fn snapped_lines(r: &CheckpointResponse, s: Style, verbose: bool) -> Vec<String> {
    let field = |k| r.snapshot.manifest.get(k).and_then(Value::as_str).unwrap_or("–");
    let id = field("id");
    let name = r
        .snapshot
        .manifest
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(id);
    let mut out = vec![format!(
        "{} {}   {}{}",
        s.ok("✓"),
        s.strong(name),
        s.dim(r.instance.as_ref().map_or("snapshot".to_owned(), |i| {
            format!("snapshot of {}", handle(i))
        })),
        r.timings_ms
            .blink
            .map(|b| s.dim(format!(" · {} blink", ui::ms(b))))
            .unwrap_or_default()
    )];
    if let Some(i) = &r.instance {
        let mut row = format!(
            "{} {}   {}",
            s.accent("⟳"),
            s.strong(handle(i)),
            s.accent(address(i))
        );
        row.push_str(&format!("   {}", s.dim("carries on")));
        if r.transferred > 0 {
            let players = if r.transferred == 1 { "player" } else { "players" };
            row.push_str(&s.dim(format!(" · {} {players} transferred", r.transferred)));
        }
        out.push(row);
        out.extend(cut_off(s, i));
    }
    if let Some(l) = r.memory.and_then(short_of_memory) {
        out.push(s.dim(format!("  {l}")));
    }
    if !r.forks.is_empty() {
        out.extend(spawned_lines(&r.forks, s, false, None));
    }
    if verbose {
        let t = &r.timings_ms;
        out.push(s.dim(format!(
            "  {} · admit {} · stage {} · prep {} · drain {} · snapshot {} · hot {} · commit {} · restore {} · total {}",
            id,
            ms(t.admit),
            ms(t.stage),
            ms(t.prep),
            ms(t.drain),
            ms(t.snapshot),
            ms(t.hot),
            ms(t.commit),
            ms(t.restore),
            ms(t.total)
        )));
    }
    let spawn = format!("propel-engine spawn {name}");
    let rollback = r
        .instance
        .as_ref()
        .map(|i| format!("propel-engine reset {}", handle(i)));
    let hints: Vec<(&str, &str)> = rollback
        .iter()
        .map(|r| ("rollback", r.as_str()))
        .chain([("spawn", spawn.as_str())])
        .collect();
    out.push(s.hints(&hints));
    out
}

pub fn snap(c: &Client, a: &SnapArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let (forks, instance) = a.forks_of()?;
    let target = pick(c, instance, "propel-engine snap <name>")?;
    let req = CheckpointRequest {
        name: a.name.clone(),
        spawn: forks,
        timeout_ms: a.timeout.as_millis().max(1),
        prep: a.prep,
        restore_successor: true,
    };
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json, SLOW);
    sp.set_phase(&format!("Snapshotting {target}"), "players stay connected");
    // Its waits for capacity, the players, the successor and the forks, and what they don't
    // bound: the memory written out, through a slow disk at worst.
    let budget = Duration::from_millis(req.timeout_ms)
        .saturating_mul(4)
        .saturating_add(Duration::from_secs(15 * 60));
    let mut r: CheckpointResponse = c.patient(budget).call(
        "POST",
        &format!("/v1/instances/{}/checkpoint", seg(&target)),
        Some(&req),
    )?;
    sp.clear();
    r.instance = for_client(c, Vec::from_iter(r.instance)).pop();
    r.forks = for_client(c, r.forks);
    if o.json {
        emit_json(out, &r)?;
    } else if o.quiet {
        let id = r
            .snapshot
            .manifest
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        line(out, id)?;
    } else {
        snapped_lines(&r, o.style(), o.verbose > 0)
            .into_iter()
            .try_for_each(|l| line(out, l))?;
    }
    // The snapshot and the instance that carries on are there; the forks are not.
    match r.fork_error {
        Some(e) => Err(PropelError::Reported(e)),
        None => Ok(()),
    }
}

/// The exec request a command line asks for (`line`: the console line, `None` with --shell).
pub fn exec_request(a: &ExecArgs, line: Option<&str>) -> ExecRequest {
    let r = &a.flags;
    let timeout_ms = Some(r.timeout.as_millis().max(1));
    if r.shell {
        return ExecRequest {
            shell: true,
            argv: Some(r.argv.clone()),
            timeout_ms,
            ..ExecRequest::default()
        };
    }
    ExecRequest {
        line: line.map(str::to_owned),
        expect: r.expect.clone(),
        idle_ms: Some(r.idle.as_millis()),
        timeout_ms,
        ..ExecRequest::default()
    }
}

pub fn exec(c: &Client, a: &ExecArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let (instance, console) = a.target().map_err(PropelError::InvalidArgument)?;
    let usage = if a.flags.shell {
        "propel-engine exec <name> --shell -- ARGV…"
    } else {
        "propel-engine exec <name> LINE"
    };
    let target = pick(c, instance, usage)?;
    let path = format!("/v1/instances/{}/exec", seg(&target));
    let req = exec_request(a, console);
    let v: Value = c
        .patient(std::time::Duration::from_millis(req.timeout_ms.unwrap_or(0)))
        .call("POST", &path, Some(&req))?;
    if a.flags.shell {
        let r: ShellExecResponse = serde_json::from_value(v).map_err(bad_answer)?;
        if o.json {
            emit_json(out, &r)?;
        } else {
            write!(out, "{}", r.stdout).map_err(PropelError::internal)?;
            write!(err, "{}", r.stderr).map_err(PropelError::internal)?;
        }
        crate::exit_with(r.status);
        return Ok(());
    }
    let r: ExecResponse = serde_json::from_value(v).map_err(bad_answer)?;
    if o.json {
        return emit_json(out, &r);
    }
    r.lines.iter().try_for_each(|l| line(out, l))
}

/// A line to stdout; `false` once its reader is gone (`propel-engine logs -f x | head`), which ends
/// the stream quietly.
pub fn write_or_stop(out: &mut dyn Write, s: &str) -> Result<bool> {
    match writeln!(out, "{s}").and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(PropelError::internal(e)),
    }
}

/// The logs route of `instance` with the command line's query.
pub fn logs_path(instance: &str, a: &LogsArgs) -> String {
    let mut q = vec![];
    if let Some(f) = a.from {
        q.push(format!("from={f}"));
    }
    if a.follow {
        q.push("follow=true".to_owned());
    }
    let path = format!("/v1/instances/{}/logs", seg(instance));
    if q.is_empty() {
        path
    } else {
        format!("{path}?{}", q.join("&"))
    }
}

/// The Paper log: the text of each line, or with `--json` each line's [`LogEvent`]. Humans don't
/// see an offline server's Mojang-discovery retries ([`NoiseFilter`]) unless `--raw` or `-v`.
pub fn logs(c: &Client, a: &LogsArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let mut target = pick(c, a.instance.as_deref(), "propel-engine logs <name>")?;
    if a.follow {
        // Followed by its id: a reset's or checkpoint's successor (same name) is another
        // instance, whose state says nothing about how this one's log ended.
        if let Ok(i) = c.get::<Instance>(&format!("/v1/instances/{}", seg(&target))) {
            target = i.id;
        }
    }
    let mut filter = (!o.json && !a.raw && o.verbose == 0).then(NoiseFilter::new);
    let mut open = true;
    c.stream::<()>("GET", &logs_path(&target, a), None, |l| {
        if o.json {
            open = write_or_stop(out, l)?;
            return Ok(open);
        }
        let e: LogEvent = serde_json::from_str(l)
            .map_err(|e| PropelError::Internal(format!("the daemon's log stream: {e}")))?;
        let lines = match &mut filter {
            Some(f) => f.push(&e.text),
            None => vec![e.text],
        };
        for x in &lines {
            open = write_or_stop(out, x)?;
            if !open {
                break;
            }
        }
        Ok(open)
    })?;
    if open && let Some(held) = filter.as_mut().and_then(NoiseFilter::finish) {
        write_or_stop(out, &held)?;
    }
    if a.follow && open {
        // The follow ended with the instance: a crash is the command's failure too, so a
        // script watching `logs -f` sees it.
        return followed_to_the_end(c, &target);
    }
    Ok(())
}

/// How long a `logs -f` that ended waits for its instance to leave `ready`: a VM that died is
/// listed `crashed` once the daemon's monitor notices (every 50 ms), maybe after the stream
/// ended.
const FOLLOW_SETTLE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(2)
};

/// After a `logs -f` that ran until instance `target` ended: its error when it crashed or
/// failed, or when it is still `ready` once settled (its server process exited, ending its log,
/// in a VM that runs on); else nothing (a `kill`, a `hibernate`, a daemon gone).
fn followed_to_the_end(c: &Client, target: &str) -> Result<()> {
    let settled = std::time::Instant::now() + FOLLOW_SETTLE;
    let i = loop {
        let Ok(i) = c.get::<Instance>(&format!("/v1/instances/{}", seg(target))) else {
            return Ok(());
        };
        let running = matches!(i.state, InstanceState::Ready | InstanceState::Starting);
        if !running || std::time::Instant::now() >= settled {
            break i;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let name = i.name.as_deref().unwrap_or(&i.id);
    Err(match i.state {
        InstanceState::Crashed | InstanceState::Failed => match i.error {
            Some(e) => PropelError::Reported(e),
            None => PropelError::GuestCrashed {
                message: format!("instance {name} {}", i.state),
                log_tail: Vec::new(),
            },
        },
        InstanceState::Ready | InstanceState::Starting => PropelError::GuestCrashed {
            message: format!(
                "the server of instance {name} exited: its log ended while the instance is still {} (`propel-engine kill {name}`)",
                i.state
            ),
            log_tail: Vec::new(),
        },
        _ => return Ok(()),
    })
}

/// `ping <INSTANCE>`: a running instance's forwarded game port. Through a daemon on another host
/// (`--host http://HOST:PORT`), its loopback address is on that host.
pub fn ping_target(c: &Client, arg: &str) -> Result<Vec<std::net::SocketAddr>> {
    let i: Instance = c.get(&format!("/v1/instances/{}", seg(arg)))?;
    let gone = || PropelError::NotFound {
        kind: "running instance".into(),
        id: format!("{} ({})", i.id, i.state),
    };
    if !is_live(&i) {
        return Err(gone());
    }
    let addr = i.ports.first().and_then(|p| p.host.as_deref()).ok_or_else(gone)?;
    let a: std::net::SocketAddr = addr
        .parse()
        .map_err(|e| PropelError::Internal(format!("{addr}: {e}")))?;
    if let Target::Tcp { addr: daemon, .. } = &c.target
        && a.ip().is_loopback()
    {
        let host = daemon.rsplit_once(':').map_or(daemon.as_str(), |(h, _)| h);
        return propel_core::mc::slp::resolve(&format!("{host}:{}", a.port()))
            .map_err(PropelError::InvalidArgument);
    }
    Ok(vec![a])
}

pub fn kill(c: &Client, a: &KillArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    // (what to send, what to call it)
    let mut targets: Vec<(String, String)> = Vec::new();
    let mut add = |id: &str, shown: &str| {
        if !targets.iter().any(|(t, _)| t == id) {
            targets.push((id.to_owned(), shown.to_owned()));
        }
    };
    if a.all || a.snapshot.is_some() {
        // Exited ones too: killing one forgets its record.
        let v = list(c, true)?;
        let ids = match &a.snapshot {
            Some(s) => Some(snapshot_ids(c, s)?),
            None => None,
        };
        v.iter()
            .filter(|i| a.all || ids.as_ref().is_some_and(|ids| ids.contains(&i.snapshot)))
            .for_each(|i| add(&i.id, handle(i)));
    } else if a.instances.is_empty() {
        // `propel-engine kill`: the only running instance; none running is nothing to do.
        let v = list(c, false)?;
        if v.iter().any(is_live) {
            let one = sole(&v, "propel-engine kill <name>  or  propel-engine kill --all")?;
            add(&one.id, handle(one));
        } else if o.json {
            return emit_json(out, &Vec::<DeleteInstanceResponse>::new());
        } else {
            return if o.quiet {
                Ok(())
            } else {
                line(out, "No running instances.")
            };
        }
    }
    a.instances.iter().for_each(|i| add(i, i));
    // Every target is tried; the first failure is the result, after what did go is reported.
    let mut done: Vec<(DeleteInstanceResponse, String)> = Vec::new();
    let mut failed = None;
    let query = if a.force { "?force=true" } else { "" };
    for (t, shown) in &targets {
        match c.call::<(), DeleteInstanceResponse>(
            "DELETE",
            &format!("/v1/instances/{}{query}", seg(t)),
            None,
        ) {
            Ok(r) => done.push((r, shown.clone())),
            Err(e) if a.ignore_missing && e.code() == ErrorCode::NotFound => {}
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    let s = o.style();
    let shown = if o.json {
        // One JSON document: the error, when there is one.
        match failed {
            Some(e) => return Err(e),
            None => emit_json(out, &done.iter().map(|(r, _)| r).collect::<Vec<_>>()),
        }
    } else if o.quiet {
        Ok(())
    } else if done.is_empty() && failed.is_none() {
        line(out, "No instances to kill.")
    } else {
        done.iter()
            .try_for_each(|(_, shown)| line(out, format!("{} Stopped {}", s.ok("✓"), s.strong(shown))))
    };
    match failed {
        Some(e) => Err(e),
        None => shown,
    }
}

/// The only asleep or stopped instance, for `wake` without an argument.
pub fn sole_sleeping(v: &[Instance]) -> Result<&Instance> {
    let sleeping: Vec<&Instance> = v.iter().filter(|i| i.state.is_sleeping()).collect();
    match sleeping.as_slice() {
        [one] => Ok(one),
        [] => Err(hinted(
            ErrorCode::NotFound,
            "no asleep instance",
            "propel-engine hibernate",
            json!({"kind": "instance"}),
        )),
        many => {
            let names: Vec<&str> = many.iter().map(|i| handle(i)).collect();
            Err(hinted(
                ErrorCode::InvalidArgument,
                format!(
                    "{} instances are asleep: {}; name one",
                    many.len(),
                    names.join(", ")
                ),
                "propel-engine wake <name>",
                json!({"instances": names}),
            ))
        }
    }
}

/// How long the daemon may take on a hibernate: its own timeout (drain and flush), then the
/// snapshot and its compression.
pub const HIBERNATE_BUDGET: Duration = Duration::from_secs(10 * 60);

/// What `hibernate` prints once its instance is asleep: the phases' times, and how to wake it.
pub fn asleep_lines(i: &Instance, s: Style, sole: bool) -> Vec<String> {
    let t = &i.timings_ms;
    let took = t.hibernate.map(ui::ms).unwrap_or_default();
    let mut out = vec![
        format!("{} {} asleep   {}", s.ok("✓"), s.strong(handle(i)), s.dim(took))
            .trim_end()
            .to_owned(),
    ];
    let parts: Vec<String> = [
        ("prep", t.prep),
        ("drain", t.drain),
        ("flush", t.flush),
        ("snapshot", t.snapshot),
        ("compress", t.compress),
        ("commit", t.commit),
    ]
    .iter()
    .filter_map(|(k, v)| v.map(|v| format!("{k} {}", ui::ms(v))))
    .collect();
    if !parts.is_empty() {
        out.push(s.dim(format!("  {}", parts.join(" · "))));
    }
    let wake = if sole {
        "propel-engine wake".to_owned()
    } else {
        format!("propel-engine wake {}", handle(i))
    };
    out.push(s.hints(&[("wake", &wake)]));
    out
}

pub fn hibernate(
    c: &Client,
    a: &HibernateArgs,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let target = pick(c, a.instance.as_deref(), "propel-engine hibernate <name>")?;
    let req = HibernateRequest {
        players: if a.kick {
            HibernatePlayers::Kick
        } else {
            HibernatePlayers::Refuse
        },
        timeout_ms: a.timeout.as_millis().max(1),
        push: a.push,
    };
    let mut sp = Spinner::new(o.ui, o.quiet || o.json, err).layout(crate::build::LAYOUT);
    sp.set_phase("hibernate", &target);
    let mut end: Option<Result<Instance>> = None;
    c.patient(Duration::from_millis(req.timeout_ms).saturating_add(HIBERNATE_BUDGET))
        .stream(
            "POST",
            &format!("/v1/instances/{}/hibernate", seg(&target)),
            Some(&req),
            |l| {
                let ev: HibernateEvent = serde_json::from_str(l)
                    .map_err(|e| PropelError::Internal(format!("the daemon's hibernate stream: {e}")))?;
                match ev {
                    HibernateEvent::Progress { phase, msg } => {
                        sp.advance(phase.as_str(), msg.as_deref().unwrap_or(""));
                        Ok(true)
                    }
                    HibernateEvent::Result { instance } => {
                        end = Some(Ok(*instance));
                        Ok(false)
                    }
                    HibernateEvent::Error { error } => {
                        end = Some(Err(PropelError::Reported(error)));
                        Ok(false)
                    }
                }
            },
        )?;
    let i = end.unwrap_or_else(|| {
        Err(PropelError::DaemonUnreachable {
            host: c.target.to_string(),
            message: "the hibernate stream ended without a result (did the daemon stop?)".into(),
        })
    })?;
    sp.finish_phase(None);
    drop(sp);
    if o.json {
        return emit_json(out, &i);
    }
    if o.quiet {
        return line(out, &i.id);
    }
    // `propel-engine wake` alone only while it is the one instance asleep (else the hint names it).
    let sole = a.instance.is_none() && list(c, false).is_ok_and(|l| sole_sleeping(&l).is_ok());
    asleep_lines(&i, o.style(), sole)
        .into_iter()
        .try_for_each(|l| line(out, l))
}

/// How long a wake may take: its ready timeout, or a cold boot of the world.
pub fn wake_budget(r: &WakeRequest) -> Duration {
    cold_boot_budget(Duration::from_millis(r.timeout_ms).max(COLD_BOOT_READY)) + Duration::from_secs(60)
}

pub fn wake(c: &Client, a: &WakeArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    let target = match &a.instance {
        Some(t) => t.clone(),
        None => handle(sole_sleeping(&list(c, false)?)?).to_owned(),
    };
    let req = WakeRequest {
        timeout_ms: a.timeout.as_millis().max(1),
        clock_offset_ms: a.clock_offset.map(|d| d.as_millis()),
    };
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json, SLOW);
    sp.set_phase(
        &format!("Waking {target}"),
        "restores its memory, or boots its world",
    );
    let i: Instance = c.patient(wake_budget(&req)).call(
        "POST",
        &format!("/v1/instances/{}/wake", seg(&target)),
        Some(&req),
    )?;
    sp.clear();
    emit_spawned(c, &for_client(c, vec![i]), false, None, o, out)
}
