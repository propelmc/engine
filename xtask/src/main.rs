//! `cargo xtask` — build orchestration that doesn't belong in `build.rs`.
//!
//! - `cargo xtask agent [--check] [--jdk JAVA_HOME]`: reproducibly builds
//!   `guest/propel-guard-agent.jar` from the verbatim Gate B sources with the pinned JDK
//!   (`guest/agent/jdk.toml`, downloaded and sha256-verified into `.xtask/`), and writes
//!   `guest/agent/SHA256`. `--check` rebuilds into scratch space and fails unless the result is
//!   byte-identical to the committed jar (the CI `agent-repro` job).
//! - `cargo xtask flush-plugin [--check] [--jdk JAVA_HOME]`: the same for
//!   `guest/propel-flush.jar` (durable mode's flush plugin) from `guest/flush/src` and
//!   `resources`, compiled against the compile-only Bukkit stubs in `guest/flush/stubs` (never
//!   packaged), with the agent's pinned JDK; the sha256 goes to `guest/flush/SHA256`.
//! - `cargo xtask renew-agent [--check] [--jdk JAVA_HOME]`: the same for
//!   `guest/propel-renew-agent.jar` (a restored JVM's own random numbers) from `guest/renew/src`,
//!   pinned in `guest/renew/SHA256`. Each run also tries the agent out in that JDK
//!   (`guest/renew/check`).
//! - `cargo xtask load-agent [--check] [--jdk JAVA_HOME]`: the same for
//!   `guest/propel-load-agent.jar` (plugins for a server that runs already) from `guest/load/src`,
//!   compiled against `guest/load/stubs`, tried out with `guest/load/check` and pinned in
//!   `guest/load/SHA256`.
//! - `cargo xtask dist [--target TRIPLE]`: builds the same-arch static-musl guest init, then
//!   `propel-engine` with it embedded (`PROPEL_GUEST_INIT`), into `<target-dir>/dist/<triple>/`.
//!   For `*-apple-darwin` it first builds the `aarch64-unknown-linux-musl` dist and embeds that
//!   `propel-engine` (`PROPEL_LINUX_AARCH64`): the daemon the macOS client installs into its Lima
//!   VM. For `x86_64-pc-windows-msvc` it embeds the `x86_64-unknown-linux-musl` `propel-engine`
//!   (`PROPEL_LINUX_X86_64`), the daemon of the WSL2 distro: the one given in
//!   `PROPEL_LINUX_X86_64` (built on Linux, where the musl guest init builds), else built here;
//!   the Windows client embeds no guest init (it runs no VM itself) and is `propel-engine.exe`.
//!   Every binary of one run gets the same `PROPEL_BUILD_ID`, so the bridge's handshake matches.
//! - `cargo xtask lima-dev`: the `aarch64-unknown-linux-musl` dist, copied into `propel-vm` and
//!   installed as its daemon (`systemctl restart propel.service`), for `cargo run` on a Mac.
//! - `cargo xtask it --lima -- ARGS…`: the same, then the KVM integration suite
//!   (`tests/it/run.sh ARGS…`) inside `propel-vm`, in one `limactl shell`.
//! - `cargo xtask engine-manifest DIR --version-json FILE [--tag TAG]`: a release's
//!   `engine.json` and `SHA256SUMS` for its four `propel-engine-*` binaries (`release`).
//! - `cargo xtask mac-smoke`: `it --lima -- mac-smoke`, the macOS pre-release check on an Apple
//!   M3+ Mac: this build installed through `lima/install.sh` (the upgrade path), then build →
//!   spawn → the upgrade sequence over the hot snapshot → spawn → zero-kick reset → a plain
//!   `prune` → cleanup inside `propel-vm`.

#![allow(
    clippy::disallowed_macros,
    reason = "a developer tool: its prints are its interface, on one thread"
)]

mod coverage;
mod policy;
mod release;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Normalised timestamp for every jar entry (JDK `jar --date`).
const JAR_DATE: &str = "2026-01-01T00:00:00Z";
const JAR_PATH: &str = "guest/propel-guard-agent.jar";
const AGENT_DIR: &str = "guest/agent";
const FLUSH_JAR_PATH: &str = "guest/propel-flush.jar";
const FLUSH_DIR: &str = "guest/flush";
const RENEW_JAR_PATH: &str = "guest/propel-renew-agent.jar";
const RENEW_DIR: &str = "guest/renew";
const LOAD_JAR_PATH: &str = "guest/propel-load-agent.jar";
const LOAD_DIR: &str = "guest/load";
/// The flush plugin's class files target the oldest JDK a supported server runs on.
const FLUSH_RELEASE: &str = "21";

#[derive(Parser)]
#[command(name = "cargo xtask")]
enum Xtask {
    /// Reproducibly build the guard agent jar with the pinned JDK.
    Agent {
        /// Rebuild into scratch space and fail unless it is byte-identical to the committed jar.
        #[arg(long)]
        check: bool,
        /// Build with this JAVA_HOME instead of downloading the pinned JDK.
        #[arg(long, value_name = "JAVA_HOME")]
        jdk: Option<PathBuf>,
    },
    /// Reproducibly build the durable flush plugin jar with the pinned JDK.
    FlushPlugin {
        /// Rebuild into scratch space and fail unless it is byte-identical to the committed jar.
        #[arg(long)]
        check: bool,
        /// Build with this JAVA_HOME instead of downloading the pinned JDK.
        #[arg(long, value_name = "JAVA_HOME")]
        jdk: Option<PathBuf>,
    },
    /// Reproducibly build the random renewal agent jar with the pinned JDK, and check it there.
    RenewAgent {
        /// Rebuild into scratch space and fail unless it is byte-identical to the committed jar.
        #[arg(long)]
        check: bool,
        /// Build with this JAVA_HOME instead of downloading the pinned JDK.
        #[arg(long, value_name = "JAVA_HOME")]
        jdk: Option<PathBuf>,
    },
    /// Reproducibly build the plugin load agent jar with the pinned JDK, and check it there.
    LoadAgent {
        /// Rebuild into scratch space and fail unless it is byte-identical to the committed jar.
        #[arg(long)]
        check: bool,
        /// Build with this JAVA_HOME instead of downloading the pinned JDK.
        #[arg(long, value_name = "JAVA_HOME")]
        jdk: Option<PathBuf>,
    },
    /// Build the static guest init and `propel-engine` with it embedded.
    Dist {
        /// Target triple (default: the host's).
        #[arg(long, value_name = "TRIPLE")]
        target: Option<String>,
    },
    /// Cross-build the linux-aarch64 `propel-engine` and install it as the daemon of `propel-vm`.
    LimaDev,
    /// Run the KVM integration suite (`tests/it/run.sh ARGS…`) inside `propel-vm`.
    It {
        /// Inside the macOS Lima VM (the only mode: on Linux, run `tests/it/run.sh` directly).
        #[arg(long)]
        lima: bool,
        /// `run.sh` arguments, e.g. `-- build tests/it` or `-- it2 10`.
        #[arg(last = true, required = true, value_name = "ARGS")]
        args: Vec<String>,
    },
    /// The macOS pre-release smoke: `it --lima -- mac-smoke` (build, spawn, an upgrade over the
    /// hot snapshot, spawn, reset, prune, cleanup inside `propel-vm`).
    MacSmoke,
    /// Write a release's `engine.json` and `SHA256SUMS` for the four `propel-engine-*` binaries
    /// in DIR, and check them.
    EngineManifest {
        /// The release binaries' directory; the two files are written there.
        #[arg(value_name = "DIR")]
        dir: PathBuf,
        /// `propel-engine version --json` of one of the binaries.
        #[arg(long, value_name = "FILE")]
        version_json: PathBuf,
        /// The release tag (`v0.2.0`): the binaries' version must be its.
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
    },
    /// Fail unless every Rust module added since BASE has enough line coverage in an lcov report
    /// (or an exemption with its reason in xtask/coverage-exempt.txt).
    CoverageGate {
        /// The `cargo llvm-cov --lcov` report.
        #[arg(long, value_name = "FILE")]
        lcov: PathBuf,
        /// What the change is compared to, e.g. `origin/main`.
        #[arg(long, value_name = "REF")]
        base: String,
        /// The least line coverage of a new module, in percent.
        #[arg(long, value_name = "PCT", default_value_t = coverage::DEFAULT_MIN)]
        min: f64,
        /// Also append the table here (CI's job summary).
        #[arg(long, env = "GITHUB_STEP_SUMMARY", value_name = "FILE")]
        summary: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    match Xtask::parse() {
        Xtask::Agent { check, jdk } => agent(check, jdk),
        Xtask::FlushPlugin { check, jdk } => flush_plugin(check, jdk),
        Xtask::RenewAgent { check, jdk } => renew_agent(check, jdk),
        Xtask::LoadAgent { check, jdk } => load_agent(check, jdk),
        Xtask::Dist { target } => dist(target).map(drop),
        Xtask::LimaDev => lima_dev(),
        Xtask::It { lima, args } => it(lima, &args),
        Xtask::MacSmoke => it(true, &mac_smoke_args()),
        Xtask::EngineManifest {
            dir,
            version_json,
            tag,
        } => release::run(&dir, &version_json, tag.as_deref()).map(|m| print!("{m}")),
        Xtask::CoverageGate {
            lcov,
            base,
            min,
            summary,
        } => coverage::run(&root(), &lcov, &base, min, summary.as_deref()),
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn run(cmd: &mut Command) -> Result<()> {
    eprintln!("+ {cmd:?}");
    let st = cmd.status().with_context(|| format!("spawn {cmd:?}"))?;
    ensure!(st.success(), "{cmd:?} failed: {st}");
    Ok(())
}

/// One `SHA256SUMS`-style line: `<hex>  <name>`.
fn sums_line(sha: &str, name: &str) -> String {
    format!("{sha}  {name}\n")
}

/// Parses `SHA256SUMS`-style text into `(hex, name)` pairs, skipping blank lines.
fn parse_sums(text: &str) -> Result<Vec<(String, String)>> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let (sha, name) = l
                .split_once("  ")
                .with_context(|| format!("bad checksum line {l:?}"))?;
            ensure!(
                sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "bad sha256 in {l:?}"
            );
            Ok((sha.to_owned(), name.to_owned()))
        })
        .collect()
}

// ---- agent -----------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JdkPin {
    version: String,
    runtime_version: String,
    implementor: String,
    platform: BTreeMap<String, JdkAsset>,
}

impl JdkPin {
    /// `25` of `25.0.5.1+2`.
    fn major(&self) -> Result<&str> {
        self.version
            .split(['.', '+'])
            .next()
            .filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_digit()))
            .with_context(|| format!("jdk.toml version {:?} has no major version", self.version))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JdkAsset {
    url: String,
    sha256: String,
}

fn agent(check: bool, jdk: Option<PathBuf>) -> Result<()> {
    let root = root();
    let agent_dir = root.join(AGENT_DIR);
    let sources = verify_gate_b_sources(&agent_dir)?;
    let (pin, java_home) = pinned_jdk(&root, jdk)?;

    let scratch = empty_dir(root.join(".xtask/agent-build"))?;
    let classes = empty_dir(scratch.join("classes"))?;
    let mut javac = Command::new(java_home.join("bin/javac"));
    javac
        .current_dir(agent_dir.join("src"))
        .args(["--release", pin.major()?, "-Xlint:all", "-d"])
        .arg(&classes)
        .args(&sources);
    run(&mut javac)?;

    let jar_out = scratch.join("propel-guard-agent.jar");
    let mut jar = jar_command(&java_home, &jar_out, &agent_dir.join("MANIFEST.MF"));
    add_entries(&mut jar, &classes, &sorted_files(&classes, Some("class"))?);
    run(&mut jar)?;

    publish_jar(
        &root,
        check,
        &jar_out,
        JAR_PATH,
        &agent_dir.join("SHA256"),
        &pin,
        "agent",
    )
}

/// `--check`: the rebuilt jar must equal the committed one and its `SHA256` pin; otherwise the
/// rebuilt jar and its pin replace them.
fn publish_jar(
    root: &Path,
    check: bool,
    jar_out: &Path,
    jar_path: &str,
    sha_file: &Path,
    pin: &JdkPin,
    what: &str,
) -> Result<()> {
    let built = sha256_file(jar_out)?;
    let committed_jar = root.join(jar_path);
    let sha_name = sha_file
        .strip_prefix(root)
        .unwrap_or(sha_file)
        .display()
        .to_string();
    let file_name = Path::new(jar_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(jar_path);
    if check {
        let committed = sha256_file(&committed_jar).context("committed jar")?;
        let pinned = match parse_sums(&fs::read_to_string(sha_file)?)?.as_slice() {
            [(sha, _)] => sha.clone(),
            other => anyhow::bail!("{sha_name} must hold exactly one line, not {}", other.len()),
        };
        ensure!(
            pinned == committed,
            "{sha_name} ({pinned}) does not match {jar_path} ({committed})"
        );
        ensure!(
            built == committed,
            "{what} rebuild is NOT byte-identical: rebuilt {built}, committed {committed} (JDK {})",
            pin.runtime_version
        );
        println!("{what}-repro OK: {built} (JDK {})", pin.runtime_version);
    } else {
        let before = sha256_file(&committed_jar).ok();
        fs::copy(jar_out, &committed_jar)?;
        fs::write(sha_file, sums_line(&built, file_name))?;
        let note = if before.as_deref() == Some(built.as_str()) {
            "unchanged"
        } else {
            "UPDATED"
        };
        println!("{jar_path}: {built} ({note}; JDK {})", pin.runtime_version);
    }
    Ok(())
}

/// Compiles every source under `from` into `to`. Classes that aren't there come from `stubs`
/// (`-sourcepath`), which are compile-only: `-implicit:none` emits none of them.
fn javac(java_home: &Path, release: &str, from: &Path, stubs: Option<&Path>, to: &Path) -> Result<()> {
    let sources = sorted_files(from, Some("java"))?;
    ensure!(!sources.is_empty(), "no sources under {}", from.display());
    let mut javac = Command::new(java_home.join("bin/javac"));
    javac
        .current_dir(from)
        .args(["--release", release, "-Xlint:all", "-Werror"]);
    if let Some(stubs) = stubs {
        javac.args(["-implicit:none", "-sourcepath"]).arg(stubs);
    }
    run(javac.arg("-d").arg(to).args(&sources))
}

/// Builds `guest/propel-flush.jar`: `src/**/*.java` against `stubs/`, plus `resources/`, stored with
/// a fixed date like the agent.
fn flush_plugin(check: bool, jdk: Option<PathBuf>) -> Result<()> {
    let root = root();
    let dir = root.join(FLUSH_DIR);
    let (pin, java_home) = pinned_jdk(&root, jdk)?;

    let resources = sorted_files(&dir.join("resources"), None)?;
    ensure!(
        resources.iter().any(|r| r == "plugin.yml"),
        "{FLUSH_DIR}/resources must hold plugin.yml"
    );

    let scratch = empty_dir(root.join(".xtask/flush-build"))?;
    let classes = empty_dir(scratch.join("classes"))?;
    let stubs = dir.join("stubs");
    javac(
        &java_home,
        FLUSH_RELEASE,
        &dir.join("src"),
        Some(&stubs),
        &classes,
    )?;
    let class_files = sorted_files(&classes, Some("class"))?;
    ensure!(
        class_files.iter().all(|c| c.starts_with("dev/propel/flush/")),
        "stub classes leaked into the plugin: {class_files:?}"
    );

    let jar_out = scratch.join("propel-flush.jar");
    let mut jar = jar_command(&java_home, &jar_out, &dir.join("MANIFEST.MF"));
    add_entries(&mut jar, &classes, &class_files);
    add_entries(&mut jar, &dir.join("resources"), &resources);
    run(&mut jar)?;
    publish_jar(
        &root,
        check,
        &jar_out,
        FLUSH_JAR_PATH,
        &dir.join("SHA256"),
        &pin,
        "flush-plugin",
    )
}

/// Builds `guest/propel-renew-agent.jar`. The agent reaches into the pinned JDK's classes, so a new
/// one may break it without a compiler noticing: `guest/renew/check` would.
fn renew_agent(check: bool, jdk: Option<PathBuf>) -> Result<()> {
    socket_agent(check, jdk, RENEW_DIR, RENEW_JAR_PATH, "RenewCheck", "renew-agent")
}

/// Builds `guest/propel-load-agent.jar`, against stand-ins for the server's classes.
fn load_agent(check: bool, jdk: Option<PathBuf>) -> Result<()> {
    socket_agent(check, jdk, LOAD_DIR, LOAD_JAR_PATH, "LoadCheck", "load-agent")
}

/// Builds the agent `jar_path`, whose argument is the socket it listens on, from `src/` of `dir` (with
/// its `stubs/`, if it has any), like the guard agent, and runs `check_class` of `check/` with it in the
/// pinned JDK. Its arguments are the socket and `check/` itself, for what lies there besides.
fn socket_agent(
    check: bool,
    jdk: Option<PathBuf>,
    dir: &str,
    jar_path: &str,
    check_class: &str,
    what: &str,
) -> Result<()> {
    let root = root();
    let dir = root.join(dir);
    let (pin, java_home) = pinned_jdk(&root, jdk)?;
    let scratch = empty_dir(root.join(".xtask").join(format!("{what}-build")))?;
    let stubs = Some(dir.join("stubs")).filter(|s| s.is_dir());

    let classes = empty_dir(scratch.join("classes"))?;
    javac(
        &java_home,
        pin.major()?,
        &dir.join("src"),
        stubs.as_deref(),
        &classes,
    )?;
    let jar_out = scratch.join("agent.jar");
    let mut jar = jar_command(&java_home, &jar_out, &dir.join("MANIFEST.MF"));
    add_entries(&mut jar, &classes, &sorted_files(&classes, Some("class"))?);
    run(&mut jar)?;

    let check_classes = empty_dir(scratch.join("check"))?;
    let check_dir = dir.join("check");
    javac(
        &java_home,
        pin.major()?,
        &check_dir,
        Some(&dir.join("src")),
        &check_classes,
    )?;
    // Relative: a socket's path has room for about 100 bytes.
    run(Command::new(java_home.join("bin/java"))
        .current_dir(&scratch)
        .arg("-javaagent:agent.jar=agent.sock")
        .args(["-cp", "check", check_class, "agent.sock"])
        .arg(&check_dir))?;

    publish_jar(&root, check, &jar_out, jar_path, &dir.join("SHA256"), &pin, what)
}

/// `guest/agent/jdk.toml` and the JDK that it pins (`jdk`, or downloaded), verified.
fn pinned_jdk(root: &Path, jdk: Option<PathBuf>) -> Result<(JdkPin, PathBuf)> {
    let pin: JdkPin = toml::from_str(&fs::read_to_string(root.join(AGENT_DIR).join("jdk.toml"))?)
        .context("guest/agent/jdk.toml")?;
    let java_home = match jdk {
        Some(h) => h,
        None => ensure_jdk(root, &pin)?,
    };
    verify_jdk(&java_home, &pin)?;
    Ok((pin, java_home))
}

fn empty_dir(dir: PathBuf) -> Result<PathBuf> {
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// `jar --create` with what makes it reproducible, entries still to be added: stored uncompressed
/// (deflate output depends on the zlib the JDK links) and stamped with a fixed date.
fn jar_command(java_home: &Path, out: &Path, manifest: &Path) -> Command {
    let mut jar = Command::new(java_home.join("bin/jar"));
    jar.arg("--create")
        .arg(format!("--file={}", out.display()))
        .arg(format!("--manifest={}", manifest.display()))
        .arg(format!("--date={JAR_DATE}"))
        .arg("--no-compress");
    jar
}

/// Each entry by its name, in the sorted order given: a directory's traversal order differs
/// between filesystems.
fn add_entries(jar: &mut Command, dir: &Path, entries: &[String]) {
    for e in entries {
        jar.arg("-C").arg(dir).arg(e);
    }
}

/// T8: the agent ships byte-identical to Gate B's sources; any rewrite reopens Gate B. The pin
/// file must list `MANIFEST.MF` and exactly the files under `src/`, so an added source can't be
/// compiled in unpinned. Returns the pinned sources, relative to `src/`, in pin order.
fn verify_gate_b_sources(agent_dir: &Path) -> Result<Vec<String>> {
    let pins = parse_sums(&fs::read_to_string(agent_dir.join("GATE-B.sha256"))?)?;
    ensure!(!pins.is_empty(), "{AGENT_DIR}/GATE-B.sha256 pins nothing");
    for (sha, rel) in &pins {
        let actual = sha256_file(&agent_dir.join(rel))?;
        ensure!(
            actual == *sha,
            "{AGENT_DIR}/{rel} differs from Gate B ({actual} != {sha}); T8 requires verbatim sources"
        );
    }
    ensure!(
        pins.iter().any(|(_, rel)| rel == "MANIFEST.MF"),
        "{AGENT_DIR}/GATE-B.sha256 must pin MANIFEST.MF"
    );
    let mut pinned: Vec<String> = pins
        .iter()
        .filter_map(|(_, rel)| rel.strip_prefix("src/").map(str::to_owned))
        .collect();
    pinned.sort();
    let present = sorted_files(&agent_dir.join("src"), None)?;
    ensure!(
        present == pinned,
        "{AGENT_DIR}/src holds {present:?} but GATE-B.sha256 pins {pinned:?}; T8 requires exactly the Gate B sources"
    );
    let sources: Vec<String> = pinned.into_iter().filter(|r| r.ends_with(".java")).collect();
    ensure!(!sources.is_empty(), "no agent sources under {AGENT_DIR}/src");
    Ok(sources)
}

/// Relative paths (with `/`) of every file under `dir` (only `*.ext` ones if given), sorted.
fn sorted_files(dir: &Path, ext: Option<&str>) -> Result<Vec<String>> {
    fn walk(base: &Path, dir: &Path, ext: Option<&str>, out: &mut Vec<String>) -> Result<()> {
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            if p.is_dir() {
                walk(base, &p, ext, out)?;
            } else if ext.is_none_or(|ext| p.extension().is_some_and(|x| x == ext)) {
                let rel = p
                    .strip_prefix(base)?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>();
                out.push(rel.join("/"));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, ext, &mut out)?;
    out.sort();
    Ok(out)
}

fn platform_key() -> Result<String> {
    let os = std::env::consts::OS;
    ensure!(
        matches!(os, "linux" | "macos"),
        "cargo xtask agent supports linux and macos hosts, not {os}"
    );
    Ok(format!("{os}-{}", std::env::consts::ARCH))
}

fn ensure_jdk(root: &Path, pin: &JdkPin) -> Result<PathBuf> {
    let key = platform_key()?;
    let asset = pin
        .platform
        .get(&key)
        .with_context(|| format!("no pinned JDK for {key} in jdk.toml"))?;
    let home_dir = root.join(".xtask/jdk").join(format!("{}-{key}", pin.version));
    if let Some(home) = find_java_home(&home_dir) {
        return Ok(home);
    }
    let dl = root.join(".xtask/dl");
    fs::create_dir_all(&dl)?;
    let file = dl.join(asset.url.rsplit('/').next().unwrap_or("jdk.tar.gz"));
    if sha256_file(&file).ok().as_deref() != Some(asset.sha256.as_str()) {
        let part = file.with_extension("part");
        run(Command::new("curl")
            .args([
                "-fsSL",
                "--retry",
                "5",
                "--retry-all-errors",
                "--retry-delay",
                "2",
                "-o",
            ])
            .arg(&part)
            .arg(&asset.url))?;
        let got = sha256_file(&part)?;
        ensure!(
            got == asset.sha256,
            "JDK download sha256 {got} != pinned {}",
            asset.sha256
        );
        fs::rename(&part, &file)?;
    }
    let staging = empty_dir(home_dir.with_file_name(format!("{}-{key}.staging", pin.version)))?;
    run(Command::new("tar").arg("-xzf").arg(&file).arg("-C").arg(&staging))?;
    if home_dir.exists() {
        fs::remove_dir_all(&home_dir)?;
    }
    fs::rename(&staging, &home_dir)?;
    find_java_home(&home_dir).with_context(|| format!("no bin/javac under {}", home_dir.display()))
}

/// The JAVA_HOME inside an extracted Temurin tarball (`jdk-…/` on Linux, `jdk-…/Contents/Home/` on macOS).
fn find_java_home(dir: &Path) -> Option<PathBuf> {
    for e in fs::read_dir(dir).ok()?.flatten() {
        for cand in [e.path(), e.path().join("Contents/Home")] {
            if cand.join("bin/javac").is_file() && cand.join("release").is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn verify_jdk(home: &Path, pin: &JdkPin) -> Result<()> {
    let release =
        fs::read_to_string(home.join("release")).with_context(|| format!("{}/release", home.display()))?;
    let field = |k: &str| {
        release.lines().find_map(|l| {
            l.strip_prefix(&format!("{k}="))
                .map(|v| v.trim_matches('"').to_owned())
        })
    };
    let rv = field("JAVA_RUNTIME_VERSION").unwrap_or_default();
    let imp = field("IMPLEMENTOR").unwrap_or_default();
    ensure!(
        rv == pin.runtime_version && imp == pin.implementor,
        "JDK at {} is {imp} {rv}; the agent must be built with {} {} (omit --jdk to download it)",
        home.display(),
        pin.implementor,
        pin.runtime_version
    );
    Ok(())
}

// ---- dist ------------------------------------------------------------------------------------

fn host_triple() -> Result<String> {
    let out = Command::new("rustc").arg("-vV").output()?;
    String::from_utf8(out.stdout)?
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_owned))
        .context("rustc -vV has no host line")
}

fn has_zigbuild() -> bool {
    Command::new("cargo")
        .args(["zigbuild", "--help"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Cargo's target directory, honouring `CARGO_TARGET_DIR` and `build.target-dir`.
fn target_dir(root: &Path) -> Result<PathBuf> {
    #[derive(Deserialize)]
    struct Metadata {
        target_directory: PathBuf,
    }
    let out = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .context("spawn cargo metadata")?;
    ensure!(out.status.success(), "cargo metadata failed: {}", out.status);
    let m: Metadata = serde_json::from_slice(&out.stdout).context("cargo metadata output")?;
    Ok(m.target_directory)
}

/// `git` for the repository at `root` and no other: every variable that ties git to one
/// repository ([`git_local_env_vars`]: what a git hook exports, `GIT_DIR` in a linked worktree an
/// absolute path, `GIT_INDEX_FILE`, `GIT_CONFIG_PARAMETERS`, …) is dropped, so a run inside a
/// hook, or a test's scratch repository, never reaches the repository the hook runs for.
pub fn git_in(root: &Path) -> Command {
    let mut c = Command::new("git");
    for v in git_local_env_vars() {
        c.env_remove(v);
    }
    c.current_dir(root);
    c
}

/// What `git rev-parse --local-env-vars` lists (asked once; it needs no repository), and always
/// the variables a hook exports, should git not answer.
pub fn git_local_env_vars() -> &'static [String] {
    static VARS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    VARS.get_or_init(|| {
        let listed = Command::new("git")
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let mut v: Vec<String> = [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_PREFIX",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain(listed.split_whitespace().map(str::to_owned))
        .collect();
        v.sort();
        v.dedup();
        v
    })
}

/// The build id every binary of one run gets: `PROPEL_BUILD_ID`, else the short git commit
/// (what `propel-cli/build.rs` would pick), else `dev`.
fn build_id(root: &Path) -> String {
    if let Some(id) = std::env::var("PROPEL_BUILD_ID").ok().filter(|s| !s.is_empty()) {
        return id;
    }
    git_in(root)
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "dev".to_owned())
}

/// The Linux target whose `propel-engine` a darwin build embeds (the Lima VM is aarch64).
const LIMA_TARGET: &str = "aarch64-unknown-linux-musl";
/// The Linux target whose `propel-engine` a Windows build embeds (the WSL2 distro is x86_64).
const WSL_TARGET: &str = "x86_64-unknown-linux-musl";

/// The Linux daemon a client build embeds for its bridge: its target and the env var the CLI's
/// `build.rs` reads. `None` for a Linux build (it is the daemon).
fn bridge_payload(target: &str) -> Option<(&'static str, &'static str)> {
    if target.contains("apple-darwin") {
        Some((LIMA_TARGET, "PROPEL_LINUX_AARCH64"))
    } else if target.contains("windows") {
        Some((WSL_TARGET, "PROPEL_LINUX_X86_64"))
    } else {
        None
    }
}

/// The engine binary's name (`propel-cli`'s `[[bin]]`), without a Windows `.exe`.
const BIN: &str = "propel-engine";

/// The engine binary's file name on `target`.
fn exe_name(target: &str) -> &'static str {
    if target.contains("windows") {
        "propel-engine.exe"
    } else {
        BIN
    }
}

/// Where `dist` puts a target's binaries.
fn dist_dir(target_dir: &Path, target: &str) -> PathBuf {
    target_dir.join("dist").join(target)
}

/// Builds `target`'s dist (for darwin and Windows, the Linux daemon it embeds first, unless
/// given prebuilt in its env var); returns its directory.
fn dist(target: Option<String>) -> Result<PathBuf> {
    let root = root();
    let target = match target {
        Some(t) => t,
        None => host_triple()?,
    };
    let id = build_id(&root);
    ensure!(
        !target.contains("windows") || target.starts_with("x86_64"),
        "{target}: the Windows client is x86_64 only (its WSL2 daemon is x86_64)"
    );
    let payload = match bridge_payload(&target) {
        Some((linux, var)) => {
            let prebuilt = std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from);
            let bin = match prebuilt {
                Some(p) => prebuilt_payload(&p, var, &id)?,
                None => dist_one(&root, linux, None, &id)?.join(BIN),
            };
            Some((bin, var))
        }
        None => None,
    };
    dist_one(
        &root,
        &target,
        payload.as_ref().map(|(p, v)| (p.as_path(), *v)),
        &id,
    )
}

/// A prebuilt daemon given in `var`, made absolute (cargo runs the CLI's `build.rs` elsewhere),
/// and refused unless it is of this build (`id` is in its bytes, as in every `propel-engine`): a
/// client whose embedded daemon reports another build would reinstall it on every command,
/// then refuse it.
fn prebuilt_payload(p: &Path, var: &str, id: &str) -> Result<PathBuf> {
    let p = p
        .canonicalize()
        .with_context(|| format!("{var}={}", p.display()))?;
    ensure!(p.is_file(), "{var}={}: not a file", p.display());
    let bytes = fs::read(&p).with_context(|| format!("{var}={}", p.display()))?;
    ensure!(
        bytes.windows(id.len()).any(|w| w == id.as_bytes()),
        "{var}={} is not build {id}: build it with the same PROPEL_BUILD_ID (or unset {var} to build it here)",
        p.display()
    );
    Ok(p)
}

/// What the VM host in the macOS binary needs (`propel_vmhost::ENTITLEMENTS`).
const VMHOST_ENTITLEMENTS: &str = "crates/propel-vmhost/entitlements.plist";

fn dist_one(
    root: &Path,
    target: &str,
    linux_payload: Option<(&Path, &str)>,
    build_id: &str,
) -> Result<PathBuf> {
    let target_dir = target_dir(root)?;
    let arch = target.split('-').next().context("target triple")?;
    ensure!(
        matches!(arch, "x86_64" | "aarch64"),
        "propel-engine targets x86_64 and aarch64, not {arch}"
    );
    // KVM guest arch = host arch, so the guest init is built for the target's own arch.
    let guest_target = format!("{arch}-unknown-linux-musl");
    let zig = has_zigbuild();
    let builder = |linux: bool| if linux && zig { "zigbuild" } else { "build" };
    // A Windows client runs no VM: no guest init (and none builds there).
    let windows = target.contains("windows");

    let init = if windows {
        None
    } else {
        run(Command::new("cargo").current_dir(root).args([
            builder(true),
            "-p",
            "propel-guest-init",
            "--profile",
            "guest",
            "--target",
            &guest_target,
        ]))?;
        let init = target_dir.join(&guest_target).join("guest/propel-guest-init");
        ensure!(init.is_file(), "missing {}", init.display());
        Some(init)
    };

    let mut cargo = Command::new("cargo");
    if let Some(init) = &init {
        cargo.env("PROPEL_GUEST_INIT", init);
    }
    cargo.current_dir(root).env("PROPEL_BUILD_ID", build_id).args([
        builder(target.contains("linux")),
        "-p",
        "propel-cli",
        "--release",
        "--target",
        target,
    ]);
    // Only the payload this target embeds: one exported in the shell for another target never
    // ends up in this binary.
    cargo
        .env_remove("PROPEL_LINUX_AARCH64")
        .env_remove("PROPEL_LINUX_X86_64");
    if let Some((p, var)) = linux_payload {
        cargo.env(var, p);
    }
    run(&mut cargo)?;
    let exe = exe_name(target);
    let bin = target_dir.join(target).join("release").join(exe);

    let out = dist_dir(&target_dir, target);
    fs::create_dir_all(&out)?;
    fs::copy(&bin, out.join(exe))?;
    if target.contains("apple") {
        sign(root, &out.join(exe))?;
    }
    let mut sums = sums_line(&sha256_file(&out.join(exe))?, exe);
    if let Some(init) = &init {
        fs::copy(init, out.join("propel-guest-init"))?;
        sums += &sums_line(&sha256_file(&out.join("propel-guest-init"))?, "propel-guest-init");
    }
    if let Some((p, _)) = linux_payload {
        let name = format!(
            "propel-linux-{} (embedded)",
            if windows { "x86_64" } else { "aarch64" }
        );
        sums += &sums_line(&sha256_file(p)?, &name);
    }
    fs::write(out.join("SHA256SUMS"), &sums)?;
    print!("{} (build {build_id}):\n{sums}", out.display());
    Ok(out)
}

/// Signs a Mac's `bin` so that macOS lets it run VMs ([`VMHOST_ENTITLEMENTS`]). No certificate is
/// behind it (`-`): that is enough for this entitlement.
fn sign(root: &Path, bin: &Path) -> Result<()> {
    run(Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", "--entitlements"])
        .args([&root.join(VMHOST_ENTITLEMENTS), bin]))
}

// ---- lima-dev / it --lima ----------------------------------------------------------------------

/// The Lima instance the macOS bridge manages.
const LIMA_VM: &str = "propel-vm";
/// What runs inside the VM, as root, after the upload: `lima/install.sh`, the very script
/// `propel-engine` runs to upgrade its daemon (install, default idle drop-in unless one exists, let
/// it install its runtime and units, restart the daemon on it).
const INSTALL_SCRIPT: &str = include_str!("../../lima/install.sh");
/// Unpacks the suite and runs `run.sh "$@"` from it (the repo-relative paths it uses resolve).
const IT_SCRIPT: &str = "set -e; rm -rf /tmp/propel-it; mkdir -p /tmp/propel-it/work; \
     tar -xzf /tmp/propel-it.tgz -C /tmp/propel-it; cd /tmp/propel-it; \
     PROPEL=/tmp/propel-it/propel-engine IT=/tmp/propel-it/work exec tests/it/run.sh \"$@\"";
/// What of the repo the suite reads.
const IT_PATHS: [&str; 2] = ["tests/it", "crates/propel-core/tests/golden/fake-probe"];

/// One command of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    program: String,
    args: Vec<String>,
    env: Vec<(String, PathBuf)>,
}

impl Step {
    fn new(program: &str, args: &[&str]) -> Step {
        Step {
            program: program.to_owned(),
            args: args.iter().map(|&a| a.to_owned()).collect(),
            env: Vec::new(),
        }
    }

    fn limactl(lima_home: &Path, args: &[&str]) -> Step {
        let mut s = Step::new("limactl", args);
        s.env.push(("LIMA_HOME".into(), lima_home.to_path_buf()));
        s
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.args);
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c
    }
}

/// `LIMA_HOME` as the bridge uses it: `$PROPEL_HOME/lima`, else `~/.propel/lima`.
fn lima_home(propel_home: Option<PathBuf>, home: Option<PathBuf>) -> Result<PathBuf> {
    match (propel_home.filter(|p| !p.as_os_str().is_empty()), home) {
        (Some(p), _) => Ok(p.join("lima")),
        (None, Some(h)) => Ok(h.join(".propel/lima")),
        (None, None) => anyhow::bail!("neither PROPEL_HOME nor HOME is set"),
    }
}

fn lima_home_from_env() -> Result<PathBuf> {
    lima_home(
        std::env::var_os("PROPEL_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn utf8(p: &Path) -> Result<&str> {
    p.to_str()
        .with_context(|| format!("{}: not a UTF-8 path", p.display()))
}

/// Copy `propel-engine` into the VM and install it as the daemon: two SSH sessions.
fn install_plan(lima_home: &Path, propel: &Path) -> Result<Vec<Step>> {
    Ok(vec![
        Step::limactl(
            lima_home,
            &[
                "copy",
                utf8(propel)?,
                &format!("{LIMA_VM}:/tmp/propel-engine.new"),
            ],
        ),
        Step::limactl(
            lima_home,
            &[
                "shell",
                "--workdir",
                "/",
                LIMA_VM,
                "sudo",
                "sh",
                "-c",
                INSTALL_SCRIPT,
            ],
        ),
    ])
}

/// Pack the suite (and `propel-engine`), copy it in, and run it: one `limactl shell`.
fn it_plan(root: &Path, lima_home: &Path, dist: &Path, tgz: &Path, args: &[String]) -> Result<Vec<Step>> {
    let mut tar = vec!["-czf", utf8(tgz)?, "-C", utf8(root)?];
    tar.extend(IT_PATHS);
    tar.extend(["-C", utf8(dist)?, BIN]);
    let mut run = vec![
        "shell",
        "--workdir",
        "/",
        LIMA_VM,
        "sh",
        "-c",
        IT_SCRIPT,
        "run.sh",
    ];
    run.extend(args.iter().map(String::as_str));
    // macOS tar: no AppleDouble `._*` files in the archive.
    let mut pack = Step::new("tar", &tar);
    pack.env.push(("COPYFILE_DISABLE".into(), PathBuf::from("1")));
    Ok(vec![
        pack,
        Step::limactl(
            lima_home,
            &["copy", utf8(tgz)?, &format!("{LIMA_VM}:/tmp/propel-it.tgz")],
        ),
        Step::limactl(lima_home, &run),
    ])
}

fn run_plan(plan: &[Step]) -> Result<()> {
    plan.iter().try_for_each(|s| run(&mut s.command()))
}

fn lima_dev() -> Result<()> {
    let dist = dist(Some(LIMA_TARGET.into()))?;
    run_plan(&install_plan(&lima_home_from_env()?, &dist.join(BIN))?)?;
    println!("{LIMA_VM} runs the {BIN} just built; `cargo run -- …` on this Mac talks to it.");
    Ok(())
}

/// `run.sh` arguments of `cargo xtask mac-smoke`.
fn mac_smoke_args() -> Vec<String> {
    vec!["mac-smoke".into()]
}

fn it(lima: bool, args: &[String]) -> Result<()> {
    ensure!(
        lima,
        "`cargo xtask it` runs the suite inside the macOS Lima VM (--lima); on Linux run `tests/it/run.sh` directly (AGENTS.md)"
    );
    let root = root();
    let dist = dist(Some(LIMA_TARGET.into()))?;
    let home = lima_home_from_env()?;
    let tgz = target_dir(&root)?.join("propel-it.tgz");
    let mut plan = install_plan(&home, &dist.join(BIN))?;
    plan.extend(it_plan(&root, &home, &dist, &tgz, args)?);
    run_plan(&plan)
}

// The subcommands themselves are exercised end-to-end by CI (`agent-repro` runs `agent --check`,
// `musl` runs `dist` for both arches, `macos` the darwin dist). These tests pin the pure helpers
// they rely on, and the exact command plans of `lima-dev` and `it --lima` (which need a Mac with
// propel-vm to run for real).
#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever ties git to the hook's repository is dropped, the variables git itself lists
    /// included (`GIT_CONFIG_PARAMETERS`: a hook's `-c` options).
    #[test]
    fn git_in_drops_every_repository_variable() {
        let vars = git_local_env_vars();
        for v in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_CONFIG_PARAMETERS",
            "GIT_COMMON_DIR",
        ] {
            assert!(vars.iter().any(|x| x == v), "{v}: {vars:?}");
        }
        let c = git_in(Path::new("/"));
        let removed: Vec<_> = c
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(removed.len(), vars.len());
        assert!(vars.iter().all(|v| removed.contains(v)));
        assert_eq!(c.get_current_dir(), Some(Path::new("/")));
    }

    #[test]
    fn cli_parses_and_rejects_typos() {
        use clap::CommandFactory;
        Xtask::command().debug_assert();
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "agent", "--check", "--jdk", "/opt/jdk"]).unwrap(),
            Xtask::Agent { check: true, jdk: Some(p) } if p == Path::new("/opt/jdk")
        ));
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "flush-plugin", "--check"]).unwrap(),
            Xtask::FlushPlugin {
                check: true,
                jdk: None
            }
        ));
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "renew-agent", "--check"]).unwrap(),
            Xtask::RenewAgent {
                check: true,
                jdk: None
            }
        ));
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "load-agent", "--check"]).unwrap(),
            Xtask::LoadAgent {
                check: true,
                jdk: None
            }
        ));
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "dist"]).unwrap(),
            Xtask::Dist { target: None }
        ));
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "engine-manifest", "out", "--version-json", "v.json", "--tag", "v1.0.0"])
                .unwrap(),
            Xtask::EngineManifest { dir, version_json, tag: Some(t) }
                if dir == Path::new("out") && version_json == Path::new("v.json") && t == "v1.0.0"
        ));
        for bad in [
            &["xtask", "flush-plugin", "--chek"][..],
            &["xtask", "renew-agent", "--chek"][..],
            &["xtask", "load-agent", "--chek"][..],
            &["xtask", "agent", "--chek"][..],
            &["xtask", "agent", "--jdk"],
            &["xtask", "nope"],
            &["xtask", "engine-manifest", "out"],
        ] {
            assert!(Xtask::try_parse_from(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn lima_subcommands_parse() {
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "lima-dev"]).unwrap(),
            Xtask::LimaDev
        ));
        let Xtask::It { lima, args } =
            Xtask::try_parse_from(["xtask", "it", "--lima", "--", "it2", "10"]).unwrap()
        else {
            panic!()
        };
        assert!(lima);
        assert_eq!(args, ["it2", "10"]);
        // run.sh arguments are required, and pass through untouched (flags included).
        assert!(Xtask::try_parse_from(["xtask", "it", "--lima"]).is_err());
        let Xtask::It { args, .. } =
            Xtask::try_parse_from(["xtask", "it", "--lima", "--", "it4", "+24h", "--x"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(args, ["it4", "+24h", "--x"]);
        assert!(matches!(
            Xtask::try_parse_from(["xtask", "mac-smoke"]).unwrap(),
            Xtask::MacSmoke
        ));
        assert_eq!(mac_smoke_args(), ["mac-smoke"]);
        assert!(Xtask::try_parse_from(["xtask", "mac-smoke", "--", "it2"]).is_err());
        let e = it(false, &["it2".into()]).unwrap_err().to_string();
        assert!(e.contains("--lima") && e.contains("tests/it/run.sh"), "{e}");
    }

    #[test]
    fn lima_home_follows_the_bridge() {
        assert_eq!(
            lima_home(Some("/p".into()), Some("/h".into())).unwrap(),
            Path::new("/p/lima")
        );
        assert_eq!(
            lima_home(Some("".into()), Some("/h".into())).unwrap(),
            Path::new("/h/.propel/lima")
        );
        assert!(lima_home(None, None).is_err());
        assert!(lima_home_from_env().is_ok() || std::env::var_os("HOME").is_none());
    }

    fn argv(s: &Step) -> String {
        std::iter::once(s.program.as_str())
            .chain(s.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn lima_dev_installs_like_the_bridge_upgrades() {
        let plan = install_plan(Path::new("/h/lima"), Path::new("/t/dist/propel-engine")).unwrap();
        assert_eq!(
            plan.iter().map(argv).collect::<Vec<_>>(),
            [
                "limactl copy /t/dist/propel-engine propel-vm:/tmp/propel-engine.new".to_owned(),
                format!("limactl shell --workdir / propel-vm sudo sh -c {INSTALL_SCRIPT}"),
            ]
        );
        for s in &plan {
            assert_eq!(s.env, [("LIMA_HOME".to_owned(), PathBuf::from("/h/lima"))]);
        }
        // The script installs, sets up and restarts, stopping at the first failure.
        assert!(
            INSTALL_SCRIPT
                .starts_with("set -e; install -m 0755 /tmp/propel-engine.new /usr/local/bin/propel-engine;")
        );
        assert!(
            INSTALL_SCRIPT
                .trim_end()
                .ends_with("systemctl restart propel.service")
        );
        // The CLI's upgrade runs the very same script: both include lima/install.sh.
        let cli = fs::read_to_string(root().join("crates/propel-cli/src/lima.rs")).unwrap();
        assert!(
            cli.contains(r#"include_str!("../../../lima/install.sh")"#),
            "the CLI no longer runs lima/install.sh"
        );
    }

    #[test]
    fn it_lima_packs_copies_and_runs_in_one_shell() {
        let plan = it_plan(
            Path::new("/repo"),
            Path::new("/h/lima"),
            Path::new("/t/dist"),
            Path::new("/t/it.tgz"),
            &["it2".into(), "10".into()],
        )
        .unwrap();
        assert_eq!(
            plan.iter().map(argv).collect::<Vec<_>>(),
            [
                "tar -czf /t/it.tgz -C /repo tests/it crates/propel-core/tests/golden/fake-probe -C /t/dist propel-engine".to_owned(),
                "limactl copy /t/it.tgz propel-vm:/tmp/propel-it.tgz".into(),
                format!("limactl shell --workdir / propel-vm sh -c {IT_SCRIPT} run.sh it2 10"),
            ]
        );
        assert_eq!(plan[0].env, [("COPYFILE_DISABLE".to_owned(), PathBuf::from("1"))]);
        assert_eq!(
            plan.iter()
                .filter(|s| s.args.first().is_some_and(|a| a == "shell"))
                .count(),
            1
        );
        for p in IT_PATHS {
            assert!(root().join(p).is_dir(), "{p}");
        }
        assert!(IT_SCRIPT.contains("exec tests/it/run.sh \"$@\""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn plans_refuse_non_utf8_paths() {
        use std::os::unix::ffi::OsStrExt;
        let bad = Path::new(std::ffi::OsStr::from_bytes(b"/t/\xff"));
        assert!(install_plan(Path::new("/h"), bad).is_err());
        assert!(it_plan(bad, Path::new("/h"), Path::new("/d"), Path::new("/t.tgz"), &[]).is_err());
    }

    #[test]
    fn plans_run_their_steps_in_order() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("log");
        let mut step = Step::new("sh", &["-c", "echo \"$X\" >> \"$F\""]);
        step.env.push(("X".into(), PathBuf::from("one")));
        step.env.push(("F".into(), f.clone()));
        let mut two = step.clone();
        two.env[0].1 = PathBuf::from("two");
        run_plan(&[step, two]).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "one\ntwo\n");
        assert!(run_plan(&[Step::new("false", &[]), Step::new("true", &[])]).is_err());
    }

    #[test]
    fn build_ids_and_dist_dirs() {
        let id = build_id(&root());
        assert!(!id.is_empty());
        assert_eq!(
            build_id(Path::new("/")),
            std::env::var("PROPEL_BUILD_ID")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "dev".into())
        );
        assert_eq!(
            dist_dir(Path::new("/t"), LIMA_TARGET),
            Path::new("/t/dist/aarch64-unknown-linux-musl")
        );
    }

    #[test]
    fn clients_embed_their_bridges_daemon() {
        assert_eq!(
            bridge_payload("aarch64-apple-darwin"),
            Some(("aarch64-unknown-linux-musl", "PROPEL_LINUX_AARCH64"))
        );
        assert_eq!(
            bridge_payload("x86_64-pc-windows-msvc"),
            Some(("x86_64-unknown-linux-musl", "PROPEL_LINUX_X86_64"))
        );
        assert_eq!(bridge_payload("x86_64-unknown-linux-musl"), None);
        assert_eq!(exe_name("x86_64-pc-windows-msvc"), "propel-engine.exe");
        assert_eq!(exe_name("aarch64-apple-darwin"), "propel-engine");
        assert!(dist(Some("aarch64-pc-windows-msvc".into())).is_err());
    }

    #[test]
    fn a_prebuilt_daemon_must_be_this_build() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("propel");
        fs::write(&bin, b"\x7fELF...build-abc123def456...").unwrap();
        let p = prebuilt_payload(&bin, "PROPEL_LINUX_X86_64", "abc123def456").unwrap();
        assert!(p.is_absolute());
        let e = prebuilt_payload(&bin, "PROPEL_LINUX_X86_64", "0123456789ab").unwrap_err();
        assert!(e.to_string().contains("is not build 0123456789ab"), "{e}");
        assert!(prebuilt_payload(&d.path().join("missing"), "V", "x").is_err());
        assert!(prebuilt_payload(d.path(), "V", "x").is_err(), "a directory");
    }

    #[test]
    fn checksum_lines_round_trip_and_reject_garbage() {
        let sha = "a".repeat(64);
        let text = sums_line(&sha, "x") + "\n" + &sums_line(&sha, "dir/y");
        assert_eq!(
            parse_sums(&text).unwrap(),
            [(sha.clone(), "x".to_owned()), (sha.clone(), "dir/y".to_owned())]
        );
        for bad in ["no-separator", "abc  x", &format!("{}  x", "g".repeat(64))] {
            assert!(parse_sums(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn finds_the_target_dir() {
        assert!(target_dir(&root()).unwrap().is_absolute());
    }

    #[test]
    fn sorted_files_is_stable_and_relative() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("dev/propel/guard")).unwrap();
        for f in [
            "dev/propel/guard/B.class",
            "dev/propel/guard/A$1.class",
            "dev/propel/guard/A.class",
            "x.txt",
        ] {
            fs::write(d.path().join(f), b"").unwrap();
        }
        assert_eq!(
            sorted_files(d.path(), Some("class")).unwrap(),
            [
                "dev/propel/guard/A$1.class",
                "dev/propel/guard/A.class",
                "dev/propel/guard/B.class"
            ]
        );
    }

    #[test]
    fn gate_b_sources_in_this_repo_are_verbatim() {
        let sources = verify_gate_b_sources(&root().join(AGENT_DIR)).unwrap();
        assert_eq!(
            sources,
            [
                "dev/propel/guard/GuardAgent.java",
                "dev/propel/guard/PropelClock.java"
            ]
        );
    }

    #[test]
    fn gate_b_check_rejects_changed_unpinned_and_empty_pins() {
        let pin = |d: &Path, files: &[(&str, &[u8])]| {
            let mut pins = String::new();
            for (rel, body) in files {
                let p = d.join(rel);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, body).unwrap();
                pins += &sums_line(&sha256_file(&p).unwrap(), rel);
            }
            fs::write(d.join("GATE-B.sha256"), pins).unwrap();
        };
        let err = |d: &Path| verify_gate_b_sources(d).unwrap_err().to_string();

        let d = tempfile::tempdir().unwrap();
        pin(d.path(), &[("MANIFEST.MF", b"m"), ("src/a/A.java", b"a")]);
        assert_eq!(verify_gate_b_sources(d.path()).unwrap(), ["a/A.java"]);

        fs::write(d.path().join("src/a/A.java"), b"changed").unwrap();
        assert!(err(d.path()).contains("differs from Gate B"));

        pin(d.path(), &[("MANIFEST.MF", b"m"), ("src/a/A.java", b"a")]);
        fs::write(d.path().join("src/a/Extra.java"), b"x").unwrap();
        assert!(err(d.path()).contains("exactly the Gate B sources"));

        let d = tempfile::tempdir().unwrap();
        pin(d.path(), &[("src/a/A.java", b"a")]);
        assert!(err(d.path()).contains("must pin MANIFEST.MF"));

        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("src")).unwrap();
        fs::write(d.path().join("GATE-B.sha256"), "").unwrap();
        assert!(err(d.path()).contains("pins nothing"));
        fs::write(d.path().join("GATE-B.sha256"), "no-separator\n").unwrap();
        assert!(verify_gate_b_sources(d.path()).is_err());
    }

    #[test]
    fn jdk_pin_parses_and_covers_ci_and_dev_hosts() {
        let pin: JdkPin =
            toml::from_str(&fs::read_to_string(root().join(AGENT_DIR).join("jdk.toml")).unwrap()).unwrap();
        for k in ["linux-x86_64", "linux-aarch64", "macos-aarch64", "macos-x86_64"] {
            let a = &pin.platform[k];
            assert!(
                a.url.starts_with("https://github.com/adoptium/") && a.sha256.len() == 64,
                "{k}"
            );
            assert!(
                a.url.contains(&pin.version.replace('+', "%2B")),
                "{k}: url matches the pinned version"
            );
        }
        // The jar builds on Linux and macOS hosts (windows.yml only runs these tests).
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(pin.platform.contains_key(&platform_key().unwrap()));
        }
    }

    fn fake_jdk(dir: &Path, release: &str, mac: bool) -> PathBuf {
        let home = if mac {
            dir.join("jdk-x/Contents/Home")
        } else {
            dir.join("jdk-x")
        };
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::write(home.join("bin/javac"), b"").unwrap();
        fs::write(home.join("release"), release).unwrap();
        home
    }

    #[test]
    fn finds_and_verifies_java_homes() {
        let pin = JdkPin {
            version: "25.0.5.1+2".into(),
            runtime_version: "25.0.5.1+2-LTS".into(),
            implementor: "Eclipse Adoptium".into(),
            platform: BTreeMap::new(),
        };
        let good = "IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_RUNTIME_VERSION=\"25.0.5.1+2-LTS\"\n";
        for mac in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let home = fake_jdk(d.path(), good, mac);
            assert_eq!(find_java_home(d.path()), Some(home.clone()));
            verify_jdk(&home, &pin).unwrap();
        }
        let d = tempfile::tempdir().unwrap();
        let home = fake_jdk(
            d.path(),
            "IMPLEMENTOR=\"Oracle Corporation\"\nJAVA_RUNTIME_VERSION=\"25+36\"\n",
            false,
        );
        let e = verify_jdk(&home, &pin).unwrap_err().to_string();
        assert!(
            e.contains("must be built with Eclipse Adoptium 25.0.5.1+2-LTS"),
            "{e}"
        );
        assert!(verify_jdk(d.path(), &pin).is_err(), "no release file");
        assert_eq!(find_java_home(&d.path().join("missing")), None);
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(find_java_home(empty.path()), None);
    }

    #[test]
    fn hashes_files_and_reports_the_host() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        fs::write(&f, b"").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(sha256_file(&d.path().join("missing")).is_err());
        assert!(host_triple().unwrap().contains('-'));
        run(&mut Command::new("true")).unwrap();
        assert!(run(&mut Command::new("false")).is_err());
        assert!(run(&mut Command::new("/nonexistent/binary")).is_err());
    }
}
