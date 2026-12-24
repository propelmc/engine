//! The `propel-engine` CLI. [`run`] is the whole program, with its output streams injected so tests
//! can drive it in-process; `main` only wires stdio and the exit code.

pub mod bridge;
pub(crate) mod build;
pub(crate) mod cli;
pub(crate) mod client;
pub(crate) mod connect;
pub mod ctx;
pub(crate) mod debug;
pub(crate) mod host;
pub(crate) mod instances;
pub mod lima;
pub(crate) mod logfilter;
pub mod native;
pub(crate) mod networks;
pub(crate) mod ping;
pub(crate) mod serve;
pub(crate) mod snapshots;
#[cfg(test)]
pub(crate) mod testkit;
pub mod ui;
pub(crate) mod uninstall;
pub(crate) mod vm;
pub(crate) mod volumes;
pub mod wsl;

use clap::Parser;
use cli::{Cli, Cmd, InitArgs, MetadataCmd};
use client::Client;
pub use ctx::Ctx;
use propel_core::recipe::{self, Plugin, Recipe};
use propel_core::{PropelError, Result};
use propel_proto::{ErrorCode, ErrorObject};
use serde::Serialize;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Output settings shared by every command.
#[derive(Debug, Clone, Copy)]
pub struct Out {
    pub json: bool,
    pub quiet: bool,
    pub verbose: u8,
    /// What stdout and stderr can show (colour, live progress).
    pub ui: ui::Term,
}

impl Out {
    /// Plain output (no colour, no live progress) with these flags.
    pub fn plain(json: bool, quiet: bool, verbose: u8) -> Out {
        Out {
            json,
            quiet,
            verbose,
            ui: ui::Term::plain(),
        }
    }

    /// The style for stdout.
    pub fn style(self) -> ui::Style {
        self.ui.out()
    }
}

/// Runs `propel-engine` with `args` (including argv[0]) on the real machine and terminal; returns
/// the exit code.
pub fn run<I, T>(args: I, out: &mut dyn Write, err: &mut dyn Write) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let ctx = || {
        let ctx = Ctx::from_env()?;
        // Elsewhere they are the system's.
        if cfg!(target_os = "macos") {
            propel_core::tool::look_in(&propel_core::assets::AssetStore::new(&ctx.propel_home));
        }
        Ok(ctx)
    };
    run_term(args, ui::Term::detect(), ctx, out, err)
}

/// [`run`] against an injected machine (`ctx` is built only once the arguments parse), with
/// plain output.
pub fn run_with<I, T>(
    args: I,
    ctx: impl FnOnce() -> Result<Ctx>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_term(args, ui::Term::plain(), ctx, out, err)
}

/// [`run_with`] on a terminal that shows `term`.
pub fn run_term<I, T>(
    args: I,
    term: ui::Term,
    ctx: impl FnOnce() -> Result<Ctx>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(c) => c,
        Err(e) => return clap_error(&e, args.iter().any(|a| a == "--json"), out, err),
    };
    let o = Out {
        json: cli.global.json,
        quiet: cli.global.quiet,
        verbose: cli.global.verbose,
        ui: term,
    };
    CHILD_EXIT.with(|c| c.set(None));
    match ctx().and_then(|ctx| dispatch(cli, &ctx, o, out, err)) {
        Ok(()) => CHILD_EXIT.with(std::cell::Cell::take).unwrap_or(0),
        Err(e) => {
            report(&e, o, err);
            e.exit_code()
        }
    }
}

thread_local! {
    /// The status a command that ran a child (`vm shell`, `exec --shell`) passes on.
    static CHILD_EXIT: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// Ends the command with a child's exit `status`, as a shell would: its own output already
/// said what went wrong, so no `error[…]` line follows. A status outside 1–255 (a signal) is 1.
pub(crate) fn exit_with(status: i32) {
    if status != 0 {
        let code = u8::try_from(status).ok().filter(|&c| c != 0).unwrap_or(1);
        CHILD_EXIT.with(|c| c.set(Some(code)));
    }
}

fn clap_error(e: &clap::Error, json: bool, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    use clap::error::ErrorKind::{DisplayHelp, DisplayVersion};
    match e.kind() {
        DisplayHelp | DisplayVersion => {
            let _ = write!(out, "{}", e.render());
            0
        }
        _ => {
            if json {
                report(
                    &PropelError::InvalidArgument(clap_message(&e.render().to_string())),
                    Out::plain(true, false, 0),
                    err,
                );
            } else {
                let _ = write!(err, "{}", e.render());
            }
            propel_proto::ErrorCode::InvalidArgument.exit_code()
        }
    }
}

/// A rendered clap error as one line: the error and its tips, without the usage footer.
fn clap_message(rendered: &str) -> String {
    let parts: Vec<&str> = rendered
        .lines()
        .take_while(|l| !l.starts_with("Usage:") && !l.starts_with("For more information"))
        .map(|l| l.trim().trim_start_matches("error: "))
        .filter(|l| !l.is_empty())
        .collect();
    if parts.is_empty() {
        "invalid arguments".to_owned()
    } else {
        parts.join("; ")
    }
}

/// Renders an error: the `{"error":…}` body with `--json`, else `error[code]: message` and, when
/// there is one, a `hint:` line with the command that helps.
pub fn report(e: &PropelError, o: Out, err: &mut dyn Write) {
    if o.json {
        let _ = writeln!(
            err,
            "{}",
            serde_json::to_string(&e.to_body()).expect("error bodies serialise")
        );
        return;
    }
    let s = o.ui.err();
    let code = e.code().to_string();
    let message = e.to_string();
    let _ = writeln!(
        err,
        "{} {}",
        s.error(format!("error[{code}]:")),
        after_code(&code, &message)
    );
    if let PropelError::RecipeInvalid { problems, .. } = e
        && problems.len() > 1
    {
        for p in problems {
            let _ = writeln!(err, "  - {p}");
        }
    }
    if let Some(h) = hint(e) {
        let _ = writeln!(err, "{}  {}", s.dim("hint:"), s.accent(h));
    }
}

/// `message` without a leading restatement of `code` (`internal error: `, `environment
/// unsupported: `), which `error[code]:` already says.
pub(crate) fn after_code<'a>(code: &str, message: &'a str) -> &'a str {
    let words = code.replace('_', " ");
    let alias = match code {
        "env_unsupported" => Some("environment unsupported"),
        _ => None,
    };
    for p in [Some(words.as_str()), alias].into_iter().flatten() {
        for tail in [": ", " error: "] {
            if let Some(rest) = message
                .strip_prefix(p)
                .and_then(|m| m.strip_prefix(tail))
                .filter(|r| !r.is_empty())
            {
                return rest;
            }
        }
    }
    message
}

/// The command that helps with `e`: its `details.hint`, else one by code.
pub fn hint(e: &PropelError) -> Option<String> {
    let details = e.details();
    if let Some(h) = details
        .as_ref()
        .and_then(|d| d.get("hint"))
        .and_then(serde_json::Value::as_str)
    {
        return Some(h.to_owned());
    }
    match e.code() {
        ErrorCode::SnapshotStale => Some("propel-engine spawn --rebuild-stale".into()),
        _ => None,
    }
}

/// An error with a `hint` (carried in `details.hint`, so `--json` callers see it too).
pub(crate) fn hinted(
    code: ErrorCode,
    message: impl Into<String>,
    hint: &str,
    details: serde_json::Value,
) -> PropelError {
    let mut d = match details {
        serde_json::Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    d.insert("hint".into(), hint.into());
    PropelError::Reported(ErrorObject::new(code, message).with_details(serde_json::Value::Object(d)))
}

/// One line of text output.
pub(crate) fn line(out: &mut dyn Write, s: impl AsRef<str>) -> Result<()> {
    writeln!(out, "{}", s.as_ref()).map_err(PropelError::internal)
}

pub(crate) fn emit_json<T: Serialize>(out: &mut dyn Write, v: &T) -> Result<()> {
    let s = serde_json::to_string(v).map_err(PropelError::internal)?;
    writeln!(out, "{s}").map_err(PropelError::internal)
}

/// What helps when the macOS VM is out of memory for another instance.
pub(crate) const MAC_MEMORY_HINT: &str = "propel-engine vm config --memory 8GiB";

/// `e` with [`MAC_MEMORY_HINT`] when it is the bridged daemon running out of memory
/// (`capacity_exhausted` for anything but its instance slots) and has no hint of its own.
#[cfg(test)]
pub(crate) fn mac_capacity_hint(e: PropelError) -> PropelError {
    capacity_hint(e, MAC_MEMORY_HINT)
}

/// `e` with the bridge's memory hint `with` (see [`mac_capacity_hint`]).
pub(crate) fn capacity_hint(e: PropelError, with: &str) -> PropelError {
    if e.code() != ErrorCode::CapacityExhausted || hint(&e).is_some() {
        return e;
    }
    let mut o = e.to_object();
    let resource = o
        .details
        .as_ref()
        .and_then(|d| d.get("resource"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    // Only memory is what a bigger VM gives: never slots or instances. A request refused while
    // queued names what the one ahead of it is short of, and gets the hint when that is memory.
    let unit = o
        .details
        .as_ref()
        .and_then(|d| d.get("unit"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if matches!(unit, "slots" | "instances")
        || resource.starts_with("instances")
        || resource.contains("slots")
    {
        return e;
    }
    let mut d = match o.details.take() {
        Some(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    d.insert("hint".into(), with.into());
    o.details = Some(serde_json::Value::Object(d));
    PropelError::Reported(o)
}

fn dispatch(cli: Cli, ctx: &Ctx, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let bridged = ctx.daemon_bridge().filter(|_| cli.global.host.is_none());
    let r = dispatch_cmd(&cli, ctx, o, out, err);
    match bridged {
        Some(b) => r.map_err(|e| capacity_hint(e, b.memory_hint())),
        None => r,
    }
}

fn dispatch_cmd(cli: &Cli, ctx: &Ctx, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    use bridge::Policy::{Lenient, Strict};
    // What a sleeping VM is called (only a bridge's VM sleeps).
    let vm = ctx.bridge.as_ref().map_or("the VM", |b| b.name());
    let host = cli.global.host.as_ref();
    let client = |p, err: &mut dyn Write| client::connect(ctx, host, p, o, err);
    // What only reads or ends instances never wakes a sleeping macOS VM: none run in it.
    let awake = |p, err: &mut dyn Write| client::connect_awake(ctx, host, p, o, err);
    match &cli.cmd {
        Cmd::Version => version(ctx, o, out),
        Cmd::Connect(a) => connect::run(ctx, a, host, o, out, err),
        Cmd::Uninstall(a) => uninstall::run(ctx, a, host, o, out, err),
        Cmd::Init(a) => init(a, o, out),
        Cmd::Doctor(a) => host::doctor(ctx, a, o, out),
        Cmd::Setup(a) => host::setup(ctx, a, o, out, err),
        Cmd::Build(a) => {
            let loaded = build::load(a)?;
            build::build(&client(Strict, err)?, a, loaded, o, out, err)
        }
        Cmd::Snapshots(c) => snapshots::run(&client(Strict, err)?, c, o, out),
        Cmd::Volumes(c) => volumes::run(&client(Strict, err)?, c, o, out),
        Cmd::Network(c) => networks::run(&client(Strict, err)?, c, o, out),
        Cmd::Hibernate(a) => instances::hibernate(&client(Strict, err)?, a, o, out, err),
        Cmd::Wake(a) => instances::wake(&client(Strict, err)?, a, o, out),
        Cmd::Serve(a) => serve::serve(ctx, a),
        Cmd::Spawn(a) => {
            let snapshot = instances::spawn_plan(a, Path::new("."))?;
            instances::spawn(&client(Strict, err)?, a, snapshot, o, out)
        }
        Cmd::Reset(a) => instances::reset(&client(Strict, err)?, a, o, out),
        Cmd::Snap(a) => instances::snap(&client(Strict, err)?, a, o, out),
        Cmd::Metadata(MetadataCmd::Set { args }) => {
            let (target, metadata) = instances::metadata_args(args)?;
            instances::set_metadata(&client(Strict, err)?, target, metadata, o, out)
        }
        // What drains a daemon of another build still works on it.
        Cmd::Ls(a) => match awake(Lenient, err)? {
            Some(c) => instances::ls(&c, a, o, out),
            None => instances::emit_ls(&[], o, out),
        },
        Cmd::Kill(a) => match awake(Lenient, err)? {
            Some(c) => instances::kill(&c, a, o, out),
            None => instances::kill_asleep(a, vm, o, out),
        },
        Cmd::Exec(a) => {
            a.target().map_err(PropelError::InvalidArgument)?;
            instances::exec(&client(Strict, err)?, a, o, out, err)
        }
        Cmd::Logs(a) => instances::logs(&client(Strict, err)?, a, o, out),
        // An address needs no daemon (and no VM).
        Cmd::Ping(a) if a.target.as_deref().and_then(ping::address).is_some() => {
            ping::ping(&Client::new(ctx, host), a, o, out)
        }
        Cmd::Ping(a) => match awake(Strict, err)? {
            Some(c) => ping::ping(&c, a, o, out),
            None => ping::ping_asleep(a, vm),
        },
        Cmd::Debug(c) => debug::run(ctx, c, o, out, err),
        Cmd::Vm(c) => match &ctx.bridge {
            Some(b) => vm::run(b.as_ref(), c, o, out, err),
            None => Err(PropelError::EnvUnsupported {
                message: "`propel-engine vm` manages the macOS Lima bridge and the Windows WSL2 bridge"
                    .into(),
                remedy: Some("on Linux the daemon runs natively: `sudo propel-engine setup`".into()),
            }),
        },
    }
}

fn version(ctx: &Ctx, o: Out, out: &mut dyn Write) -> Result<()> {
    // Only a Mac set up without a VM makes disks itself.
    let e2fsprogs = ctx.native.then(propel_core::tool::Source::find).flatten();
    let v = propel_proto::api::VersionInfo {
        linux_aarch64_sha256: bridge::Payload::embedded().sha256.map(str::to_owned),
        linux_x86_64_sha256: bridge::Payload::embedded_x86_64().sha256.map(str::to_owned),
        e2fsprogs: e2fsprogs.as_ref().map(|s| s.dir().display().to_string()),
        ..propel_core::version_info(env!("PROPEL_BUILD_ID_RESOLVED"))
    };
    if o.json {
        return emit_json(out, &v);
    }
    let init = match &v.guest_init_sha256 {
        Some(s) => s.clone(),
        None => "stub (dev build; `cargo xtask dist` embeds the real guest init)".to_owned(),
    };
    writeln!(
        out,
        "propel-engine {}\n  build       {}\n  api         v{}\n  agent       {}\n  guest-init  {init}",
        v.version, v.build_id, v.api, v.agent_sha256
    )
    .map_err(PropelError::internal)?;
    match (&v.linux_aarch64_sha256, cfg!(target_os = "macos")) {
        (Some(s), _) => line(out, format!("  lima-vm     {s} (linux-aarch64 daemon)")),
        (None, true) => line(
            out,
            "  lima-vm     stub (dev build; `cargo xtask dist --target aarch64-apple-darwin` embeds the daemon)",
        ),
        (None, false) => Ok(()),
    }?;
    if ctx.native {
        let which = e2fsprogs.map_or_else(
            || format!("none (`{}` installs them)", propel_core::doctor::NATIVE_SETUP),
            |s| s.to_string(),
        );
        line(out, format!("  e2fsprogs   {which}"))?;
    }
    match (&v.linux_x86_64_sha256, cfg!(windows)) {
        (Some(s), _) => line(out, format!("  wsl-vm      {s} (linux-x86_64 daemon)")),
        (None, true) => line(
            out,
            "  wsl-vm      stub (dev build; `cargo xtask dist --target x86_64-pc-windows-msvc` embeds the daemon)",
        ),
        (None, false) => Ok(()),
    }
}

#[derive(Debug, Serialize)]
struct InitResult {
    path: PathBuf,
    name: String,
    paper: String,
    eula_accepted: bool,
}

/// Creates `path` with `bytes`, failing with `AlreadyExists` rather than replacing a file.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let r = f.write_all(bytes).and_then(|()| propel_core::fsx::fsync(&f));
    if r.is_err() {
        let _ = std::fs::remove_file(path);
    }
    r
}

fn init(a: &InitArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    std::fs::create_dir_all(&a.dir).map_err(|e| PropelError::io("create", &a.dir, e))?;
    let path = a.dir.join(recipe::RECIPE_FILE);
    let exists = || {
        PropelError::InvalidArgument(format!(
            "{} already exists (use --force to overwrite)",
            path.display()
        ))
    };
    if path.exists() && !a.force {
        return Err(exists());
    }
    let name = match &a.name {
        Some(n) => n.clone(),
        None => {
            let abs = std::fs::canonicalize(&a.dir).map_err(|e| PropelError::io("resolve", &a.dir, e))?;
            abs.file_name()
                .and_then(|n| n.to_str())
                .and_then(propel_core::scaffold::name_from_dir)
                .unwrap_or_else(|| "propel-server".to_owned())
        }
    };
    let text = propel_core::scaffold::render(&propel_core::scaffold::InitOptions {
        name: name.clone(),
        paper_version: a.paper.clone(),
        accept_eula: a.accept_eula,
    })?;
    if a.force {
        propel_core::fsx::write_atomic(&path, text.as_bytes(), 0o644)?;
    } else {
        // Exclusive create: a recipe that appeared since the check above is never clobbered.
        write_new(&path, text.as_bytes()).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => exists(),
            _ => PropelError::io("write", &path, e),
        })?;
    }

    if o.json {
        return emit_json(
            out,
            &InitResult {
                path,
                name,
                paper: a.paper.clone(),
                eula_accepted: a.accept_eula,
            },
        );
    }
    if !o.quiet {
        let w = |out: &mut dyn Write, s: String| writeln!(out, "{s}").map_err(PropelError::internal);
        w(
            out,
            format!(
                "Created {} (snapshot name {name:?}, Paper {})",
                path.display(),
                a.paper
            ),
        )?;
        if !a.accept_eula {
            w(out, "Before building, accept the Minecraft EULA (https://aka.ms/MinecraftEULA): set `eula = true`.".into())?;
        }
        w(out, init_next(&a.dir))?;
    }
    Ok(())
}

/// `init`'s last line: `build` and `spawn` take the recipe in the current directory.
pub(crate) fn init_next(dir: &Path) -> String {
    let cd = if dir == Path::new(".") {
        String::new()
    } else {
        format!("cd {} && ", dir.display())
    };
    format!("next: {cd}propel-engine build && propel-engine spawn")
}

/// Resolves `propel-engine build [RECIPE]` to a file: a directory means `<dir>/propel.toml`.
pub fn recipe_path(arg: &Path) -> PathBuf {
    if arg.is_dir() {
        arg.join(recipe::RECIPE_FILE)
    } else {
        arg.to_path_buf()
    }
}

/// Everything `build` checks before touching the host: the recipe parses, validates, accepts the
/// EULA, its local `path` plugins exist, and `--name` is a valid snapshot name.
fn check_recipe(path: &Path, name: Option<&str>) -> Result<Recipe> {
    let origin = path.display().to_string();
    let text = std::fs::read_to_string(path).map_err(|e| PropelError::NotFound {
        kind: "recipe".into(),
        id: format!("{origin} ({e})"),
    })?;
    let r = Recipe::from_toml(&text, Some(&origin))?;
    r.validate_for_build(Some(&origin))?;
    if let Some(n) = name {
        propel_core::build::check_name(n)?;
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    for p in &r.plugins {
        if let Plugin::Path { path } = p {
            recipe::expand_path_plugin(dir, path, Some(&origin))?;
        }
    }
    Ok(r)
}

#[cfg(test)]
mod tests;
