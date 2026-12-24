//! `propel-engine init` — the starter `propel.toml`.
//!
//! The template is a minimal *working* recipe (Paper's newest stable build, offline guest, default VM
//! shape) with the optional sections present as comments. The EULA is never implied: without
//! `--accept-eula` the file says `eula = false` and `propel-engine build` refuses until it is
//! flipped.

use crate::recipe::validate_snapshot_name;
use crate::{PropelError, Result};

pub const DEFAULT_PAPER_VERSION: &str = "26.3";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOptions {
    pub name: String,
    pub paper_version: String,
    pub accept_eula: bool,
}

/// Turns a directory name into a valid snapshot name (`My Plugin` → `my-plugin`), or `None` if
/// nothing usable is left.
pub fn name_from_dir(dir: &str) -> Option<String> {
    let mut out = String::new();
    for c in dir.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out
        .trim_matches(|c| c == '-' || c == '.' || c == '_')
        .chars()
        .take(63)
        .collect();
    let out = out.trim_end_matches(['-', '.', '_']).to_owned();
    validate_snapshot_name(&out).is_ok().then_some(out)
}

pub fn render(opts: &InitOptions) -> Result<String> {
    validate_snapshot_name(&opts.name).map_err(|e| PropelError::InvalidArgument(format!("--name {e}")))?;
    let v = &opts.paper_version;
    if v.is_empty() || !v.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        return Err(PropelError::InvalidArgument(format!(
            "--paper {v:?} is not a Paper version"
        )));
    }
    let eula = if opts.accept_eula {
        "eula    = true                 # you accepted the Minecraft EULA: https://aka.ms/MinecraftEULA"
            .to_owned()
    } else {
        "eula    = false                # REQUIRED: set to true to accept https://aka.ms/MinecraftEULA"
            .to_owned()
    };
    // The template spells out the defaults, so it shows exactly what an omitted field means.
    let vm = crate::recipe::Vm::default();
    let snapshot = crate::recipe::SnapshotSpec::default();
    Ok(format!(
        r#"# Propel recipe. Build a snapshot with `propel-engine build`, then restore it with `propel-engine spawn {name}`.
schema = {schema}
name   = "{name}"

[server]
type    = "paper@{v}"             # the newest stable build; "paper@{v}#<build>" pins one (propel.lock records it)
{eula}

# [server.properties]            # merged over Propel's defaults: online-mode=false, white-list=false
# "view-distance" = 6

# Plugins: a single jar or a directory of jars, a Modrinth version, or a URL with its sha256.
# [[plugins]]
# source = "path"
# path   = "build/libs"           # all *.jar in the directory (or one file: "build/libs/my-plugin.jar")
# [[plugins]]
# source  = "modrinth"
# project = "luckperms"
# version = "5.5.71"

[vm]
memory_mib = {memory_mib}
vcpus      = {vcpus}

[network]
egress = "none"                  # offline guest (deterministic tests); "nat" opts into egress

[snapshot]
ready  = "{ready}"                   # ready when a real Server List Ping answers
# settle = "3s"                  # a longer pause before the snapshot, for plugins that go on after the start
# warmup_join = false            # default: one throwaway offline login before the snapshot, so a
#                                # restored server's first real join is fast (off with
#                                # online-mode or white-list)
"#,
        name = opts.name,
        schema = crate::recipe::RECIPE_SCHEMA,
        memory_mib = vm.memory_mib,
        vcpus = vm.vcpus,
        ready = snapshot.ready,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::{Build, Recipe};

    fn opts(accept: bool) -> InitOptions {
        InitOptions {
            name: "my-plugin".into(),
            paper_version: DEFAULT_PAPER_VERSION.into(),
            accept_eula: accept,
        }
    }

    #[test]
    fn template_is_a_valid_recipe_that_requires_the_eula() {
        let text = render(&opts(false)).unwrap();
        let r = Recipe::from_toml(&text, None).unwrap();
        r.validate(None).unwrap();
        assert_eq!(r.server.eula, Some(false));
        assert_eq!(r.server.version(), Some("26.3"));
        assert_eq!(r.server.build(), Some(&Build::LatestStable));
        assert_eq!(r.server.type_spec(), "paper@26.3");
        assert!(r.warmup_join(), "an offline server warms its first join");
        assert_eq!(r.name.as_deref(), Some("my-plugin"));
        assert_eq!(r.vm, crate::recipe::Vm::default(), "spelled-out defaults");
        assert_eq!(r.snapshot, crate::recipe::SnapshotSpec::default());
        let e = r.validate_for_build(None).unwrap_err();
        assert!(e.to_string().contains("server.eula: must be true"), "{e}");
    }

    #[test]
    fn accepted_template_is_buildable() {
        let r = Recipe::from_toml(&render(&opts(true)).unwrap(), None).unwrap();
        assert_eq!(r.server.eula, Some(true));
        r.validate_for_build(None).unwrap();
    }

    #[test]
    fn commented_plugin_examples_parse_when_uncommented() {
        let text = render(&opts(true)).unwrap();
        let uncommented: String = text
            .lines()
            .map(|l| match l.strip_prefix("# ") {
                Some(rest)
                    if rest.starts_with("[[plugins]]")
                        || rest.starts_with("source")
                        || rest.starts_with("path")
                        || rest.starts_with("project")
                        || rest.starts_with("version")
                        || rest.starts_with("settle")
                        || rest.starts_with("warmup_join") =>
                {
                    rest.to_owned()
                }
                _ => l.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        let r = Recipe::from_toml(&uncommented, None).unwrap();
        assert_eq!(r.plugins.len(), 2);
        assert_eq!(r.settle().as_millis(), 3_000);
        assert_eq!(r.snapshot.warmup_join, Some(false));
        r.validate_for_build(None).unwrap();
    }

    #[test]
    fn rejects_bad_names_and_versions() {
        let mut o = opts(false);
        o.name = "Bad Name".into();
        assert!(render(&o).unwrap_err().to_string().contains("--name"));
        let mut o = opts(false);
        o.paper_version = "26.3\"\nx".into();
        assert!(render(&o).unwrap_err().to_string().contains("--paper"));
        o.paper_version = String::new();
        assert!(render(&o).is_err());
    }

    #[test]
    fn derives_names_from_directories() {
        assert_eq!(name_from_dir("My Plugin").as_deref(), Some("my-plugin"));
        assert_eq!(name_from_dir("lp-demo").as_deref(), Some("lp-demo"));
        assert_eq!(name_from_dir("--x__").as_deref(), Some("x"));
        assert_eq!(name_from_dir("Ünïcode Plugin!").as_deref(), Some("n-code-plugin"));
        assert_eq!(name_from_dir("v1.2_beta").as_deref(), Some("v1.2_beta"));
        assert_eq!(name_from_dir(&"a".repeat(100)).unwrap().len(), 63);
        assert_eq!(name_from_dir("!!!"), None);
        assert_eq!(name_from_dir(""), None);
    }
}
