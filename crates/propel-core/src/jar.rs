//! Reading single entries out of a jar or another zip: a Paperclip's `META-INF/download-context`,
//! a plugin's `plugin.yml`, the vanilla bundler's `META-INF/libraries.list`, the image's fonts.
//!
//! Only what those need: the central directory (no zip64, no encryption), stored and deflated
//! entries, every entry's CRC checked, and a size cap on what is inflated. [`uses`] goes through all of a
//! plugin's classes.

use crate::digest::Sha256Hex;
use std::io::{Read, Seek, SeekFrom};

pub mod uses;

/// One central directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: String,
    method: u16,
    flags: u16,
    crc: u32,
    compressed: u64,
    size: u64,
    offset: u64,
}

/// An open jar.
#[derive(Debug)]
pub struct Jar<R> {
    r: R,
    entries: Vec<Entry>,
}

const EOCD: u32 = 0x0605_4b50;
const CDH: u32 = 0x0201_4b50;
const LFH: u32 = 0x0403_4b50;

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn io(e: std::io::Error) -> String {
    format!("reading the zip: {e}")
}

impl<R: Read + Seek> Jar<R> {
    /// Reads the central directory.
    pub fn open(mut r: R) -> Result<Jar<R>, String> {
        let len = r.seek(SeekFrom::End(0)).map_err(io)?;
        // The end record is 22 bytes plus a comment of at most 65535.
        let tail_len = len.min(22 + 65_535);
        r.seek(SeekFrom::Start(len - tail_len)).map_err(io)?;
        let mut tail = vec![0u8; usize::try_from(tail_len).expect("≤ 64 KiB")];
        r.read_exact(&mut tail).map_err(io)?;
        let at = (0..tail.len().saturating_sub(21))
            .rev()
            .find(|&i| u32_at(&tail, i) == EOCD)
            .ok_or("not a zip file (no end of central directory)")?;
        let e = &tail[at..];
        let count = u16_at(e, 10);
        let (cd_size, cd_off) = (u64::from(u32_at(e, 12)), u64::from(u32_at(e, 16)));
        if count == 0xffff || cd_off == 0xffff_ffff || cd_size == 0xffff_ffff {
            return Err("zip64 jars are not supported".into());
        }
        if cd_off.checked_add(cd_size).is_none_or(|end| end > len) {
            return Err("the central directory lies outside the file".into());
        }
        r.seek(SeekFrom::Start(cd_off)).map_err(io)?;
        let mut cd = vec![0u8; usize::try_from(cd_size).map_err(|_| "central directory too large")?];
        r.read_exact(&mut cd).map_err(io)?;
        let mut entries = Vec::with_capacity(usize::from(count));
        let mut i = 0;
        for _ in 0..count {
            if i + 46 > cd.len() || u32_at(&cd, i) != CDH {
                return Err("a corrupt central directory".into());
            }
            let (n, x, c) = (
                usize::from(u16_at(&cd, i + 28)),
                usize::from(u16_at(&cd, i + 30)),
                usize::from(u16_at(&cd, i + 32)),
            );
            let name = cd.get(i + 46..i + 46 + n).ok_or("a corrupt central directory")?;
            entries.push(Entry {
                name: String::from_utf8_lossy(name).into_owned(),
                flags: u16_at(&cd, i + 8),
                method: u16_at(&cd, i + 10),
                crc: u32_at(&cd, i + 16),
                compressed: u64::from(u32_at(&cd, i + 20)),
                size: u64::from(u32_at(&cd, i + 24)),
                offset: u64::from(u32_at(&cd, i + 42)),
            });
            i += 46 + n + x + c;
        }
        Ok(Jar { r, entries })
    }

    /// Every entry's name, in directory order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }

    /// Whether the jar has an entry by this name.
    pub fn contains(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.name == name)
    }

    /// The content of entry `name`, `None` when there is none. Refused when it inflates past
    /// `max` bytes, and when two entries carry the name: Java reads one of them, Propel can't
    /// know it checked the same one.
    pub fn read(&mut self, name: &str, max: u64) -> Result<Option<Vec<u8>>, String> {
        let mut out = Vec::new();
        Ok(self.copy(name, max, &mut out)?.map(|_| out))
    }

    /// Streams entry `name` into `out` (see [`Jar::read`]); its size, `None` when there is no
    /// such entry. The CRC is checked once everything was written: a caller verifies what it
    /// wrote (a sha256) before trusting it either way.
    pub fn copy(
        &mut self,
        name: &str,
        max: u64,
        out: &mut dyn std::io::Write,
    ) -> Result<Option<u64>, String> {
        let mut named = self.entries.iter().filter(|e| e.name == name);
        let Some(e) = named.next().cloned() else {
            return Ok(None);
        };
        if named.next().is_some() {
            return Err(format!("{name}: the jar has more than one entry by that name"));
        }
        self.copy_entry(&e, max, out).map(Some)
    }

    /// The content of each entry whose name `wanted` says yes to, in directory order, or why it can't be read:
    /// `each` gets the name too. As [`Jar::read`] otherwise.
    pub fn read_each(
        &mut self,
        wanted: impl Fn(&str) -> bool,
        max: u64,
        mut each: impl FnMut(&str, Result<&[u8], String>) -> Result<(), String>,
    ) -> Result<(), String> {
        let some: Vec<Entry> = self.entries.iter().filter(|e| wanted(&e.name)).cloned().collect();
        let mut body = Vec::new();
        for e in some {
            body.clear();
            let copied = self.copy_entry(&e, max, &mut body);
            each(&e.name, copied.map(|_| body.as_slice()))?;
        }
        Ok(())
    }

    fn copy_entry(&mut self, e: &Entry, max: u64, out: &mut dyn std::io::Write) -> Result<u64, String> {
        let name = &e.name;
        if e.size > max {
            return Err(format!("{name}: {} bytes, more than the {max} read", e.size));
        }
        if e.flags & 1 != 0 {
            return Err(format!("{name}: encrypted"));
        }
        self.r.seek(SeekFrom::Start(e.offset)).map_err(io)?;
        let mut h = [0u8; 30];
        self.r.read_exact(&mut h).map_err(io)?;
        if u32_at(&h, 0) != LFH {
            return Err(format!("{name}: a corrupt local header"));
        }
        let skip = i64::from(u16_at(&h, 26)) + i64::from(u16_at(&h, 28));
        self.r.seek(SeekFrom::Current(skip)).map_err(io)?;
        let raw = (&mut self.r).take(e.compressed);
        let mut crc = CrcWriter {
            out,
            crc: flate2::Crc::new(),
            n: 0,
        };
        let copied = match e.method {
            0 => std::io::copy(&mut raw.take(max + 1), &mut crc),
            8 => std::io::copy(
                &mut flate2::read::DeflateDecoder::new(raw).take(max + 1),
                &mut crc,
            ),
            m => return Err(format!("{name}: compression method {m} is not supported")),
        };
        let n = copied.map_err(|e| format!("{name}: {e}"))?;
        if n != e.size {
            return Err(format!("{name}: {n} bytes, the directory says {}", e.size));
        }
        if crc.crc.sum() != e.crc {
            return Err(format!("{name}: CRC mismatch"));
        }
        Ok(crc.n)
    }
}

/// Counts and CRCs what passes through to `out`.
struct CrcWriter<'a> {
    out: &'a mut dyn std::io::Write,
    crc: flate2::Crc,
    n: u64,
}

impl std::io::Write for CrcWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.out.write(buf)?;
        self.crc.update(&buf[..n]);
        self.n += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// Opens the jar at `path`.
pub fn open(path: &std::path::Path) -> Result<Jar<std::fs::File>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Jar::open(f)
}

/// Cap for the small text entries read here.
const MAX_TEXT: u64 = 1 << 20;

/// A Paperclip's `META-INF/download-context`: the vanilla jar it patches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadContext {
    pub sha256: Sha256Hex,
    pub url: String,
    /// Its name under `cache/` (`mojang_26.3.jar`).
    pub file: String,
}

pub const DOWNLOAD_CONTEXT: &str = "META-INF/download-context";

/// Parses `sha256<TAB>url<TAB>filename`.
pub fn parse_download_context(text: &str) -> Result<DownloadContext, String> {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
    let parts: Vec<&str> = line.trim().split('\t').collect();
    let [sha, url, file] = parts.as_slice() else {
        return Err(format!(
            "{DOWNLOAD_CONTEXT}: expected sha256<TAB>url<TAB>file, got {line:?}"
        ));
    };
    let sha256 = sha
        .parse()
        .map_err(|_| format!("{DOWNLOAD_CONTEXT}: {sha:?} is not a sha256"))?;
    let plain = !file.is_empty()
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && !file.starts_with('.');
    if !url.starts_with("https://") || !plain {
        return Err(format!("{DOWNLOAD_CONTEXT}: unexpected {line:?}"));
    }
    Ok(DownloadContext {
        sha256,
        url: (*url).to_owned(),
        file: (*file).to_owned(),
    })
}

/// The download context of the Paperclip at `path`; `None` when it has none (not a Paperclip).
pub fn download_context(path: &std::path::Path) -> Result<Option<DownloadContext>, String> {
    download_context_in(open(path)?)
}

/// [`download_context`] of an open jar (a remote one read by ranges, say).
pub fn download_context_in<R: Read + Seek>(mut jar: Jar<R>) -> Result<Option<DownloadContext>, String> {
    match jar.read(DOWNLOAD_CONTEXT, MAX_TEXT)? {
        None => Ok(None),
        Some(b) => parse_download_context(&String::from_utf8_lossy(&b)).map(Some),
    }
}

/// One `sha256<TAB>id<TAB>path` line of the vanilla bundler's `META-INF/libraries.list` /
/// `versions.list`: the file it unpacks to `libraries/<path>` / `versions/<path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundled {
    pub sha256: Sha256Hex,
    pub id: String,
    pub path: String,
}

pub const LIBRARIES_LIST: &str = "META-INF/libraries.list";
pub const VERSIONS_LIST: &str = "META-INF/versions.list";

pub fn parse_bundled(text: &str, what: &str) -> Result<Vec<Bundled>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let parts: Vec<&str> = l.trim_end().split('\t').collect();
            let [sha, id, path] = parts.as_slice() else {
                return Err(format!("{what}: expected sha256<TAB>id<TAB>path, got {l:?}"));
            };
            Ok(Bundled {
                sha256: sha
                    .parse()
                    .map_err(|_| format!("{what}: {sha:?} is not a sha256"))?,
                id: (*id).to_owned(),
                path: (*path).to_owned(),
            })
        })
        .collect()
}

/// The vanilla bundler's `(libraries.list, versions.list)`.
pub fn bundled(path: &std::path::Path) -> Result<(Vec<Bundled>, Vec<Bundled>), String> {
    let mut jar = open(path)?;
    let mut list = |name: &str| -> Result<Vec<Bundled>, String> {
        let b = jar
            .read(name, MAX_TEXT)?
            .ok_or_else(|| format!("the vanilla jar has no {name}"))?;
        parse_bundled(&String::from_utf8_lossy(&b), name)
    };
    Ok((list(LIBRARIES_LIST)?, list(VERSIONS_LIST)?))
}

/// A Paperclip's `META-INF/main-class`: the server's main class it starts.
pub const MAIN_CLASS: &str = "META-INF/main-class";
/// A Paperclip's `META-INF/patches.list`: the files it patches out of the vanilla jar.
pub const PATCHES_LIST: &str = "META-INF/patches.list";
pub const MANIFEST: &str = "META-INF/MANIFEST.MF";

/// Whether `p` is a plain relative path a bundler list may name: `/`-separated components of
/// `[A-Za-z0-9._+-]`, none empty, `.` or `..`, no leading `/` (so it can't leave the directory it
/// is joined to, and needs no quoting anywhere).
pub fn plain_rel_path(p: &str) -> bool {
    !p.is_empty()
        && p.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "._+-".contains(ch))
        })
}

/// Parses `META-INF/main-class`: one Java binary class name (`org.bukkit.craftbukkit.Main`).
pub fn parse_main_class(text: &str) -> Result<String, String> {
    let name = text.trim();
    let ident = |s: &str| {
        let mut cs = s.chars();
        cs.next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            && cs.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    };
    if name.len() > 512 || !name.split('.').all(ident) {
        return Err(format!("{MAIN_CLASS}: {name:?} is not a Java class name"));
    }
    Ok(name.to_owned())
}

/// One `META-INF/patches.list` line: `location<TAB>original sha256<TAB>patch sha256<TAB>output
/// sha256<TAB>original path<TAB>patch path<TAB>output path`. The original is
/// `META-INF/<location>/<original path>` in the vanilla jar, the patch the same in the Paperclip,
/// the output `<location>/<output path>` in the server directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchLine {
    pub location: String,
    pub original_sha256: Sha256Hex,
    pub patch_sha256: Sha256Hex,
    pub output_sha256: Sha256Hex,
    pub original: String,
    pub patch: String,
    pub output: String,
}

pub fn parse_patches(text: &str) -> Result<Vec<PatchLine>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f: Vec<&str> = l.trim_end().split('\t').collect();
            let [location, o, p, out, op, pp, outp] = f.as_slice() else {
                return Err(format!(
                    "{PATCHES_LIST}: expected 7 tab-separated fields, got {l:?}"
                ));
            };
            let sha = |s: &str| {
                s.parse::<Sha256Hex>()
                    .map_err(|_| format!("{PATCHES_LIST}: {s:?} is not a sha256"))
            };
            if !matches!(*location, "versions" | "libraries") {
                return Err(format!("{PATCHES_LIST}: unknown location {location:?}"));
            }
            for path in [op, pp, outp] {
                if !plain_rel_path(path) {
                    return Err(format!("{PATCHES_LIST}: {path:?} is not a plain relative path"));
                }
            }
            Ok(PatchLine {
                location: (*location).to_owned(),
                original_sha256: sha(o)?,
                patch_sha256: sha(p)?,
                output_sha256: sha(out)?,
                original: (*op).to_owned(),
                patch: (*pp).to_owned(),
                output: (*outp).to_owned(),
            })
        })
        .collect()
}

/// The value of main attribute `key` in a `META-INF/MANIFEST.MF` (continuation lines joined).
pub fn manifest_attribute(text: &str, key: &str) -> Option<String> {
    let mut joined: Vec<String> = Vec::new();
    for l in text.lines() {
        if l.is_empty() {
            break; // the main section ends at the first blank line
        }
        match (l.strip_prefix(' '), joined.last_mut()) {
            (Some(cont), Some(last)) => last.push_str(cont),
            _ => joined.push(l.to_owned()),
        }
    }
    joined.iter().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(key).then(|| v.trim().to_owned())
    })
}

/// Folia runs only plugins that declare `folia-supported: true` in their `paper-plugin.yml`
/// (read first) or `plugin.yml`. `Ok(())`, or why not.
pub fn folia_supported(path: &std::path::Path) -> Result<(), String> {
    let mut jar = open(path)?;
    for name in ["paper-plugin.yml", "plugin.yml"] {
        if let Some(b) = jar.read(name, MAX_TEXT)? {
            return match yaml_top_level(&String::from_utf8_lossy(&b), "folia-supported") {
                Yaml::Value(v) if yaml_true(&v) => Ok(()),
                Yaml::Value(v) => Err(format!("its {name} says folia-supported: {v}")),
                Yaml::Absent => Err(format!("its {name} does not declare folia-supported: true")),
                Yaml::Unclear => Err(format!("Propel can't read folia-supported in its {name}")),
            };
        }
    }
    Err("it has no plugin.yml or paper-plugin.yml".into())
}

/// Why a plugin may shape the world before Paper generates it, or `None`: a `plugin.yml` or
/// `paper-plugin.yml` that says `load: STARTUP` (read as Bukkit does: upper-cased, non-word
/// characters dropped) or a `paper-plugin.yml` with a `bootstrapper`. A jar with neither file,
/// or one Propel can't read, may shape it too (it can't tell).
pub fn world_hook(path: &std::path::Path) -> Option<String> {
    let mut jar = match open(path) {
        Ok(j) => j,
        Err(e) => return Some(format!("it can't be read ({e})")),
    };
    let mut found = false;
    for name in ["paper-plugin.yml", "plugin.yml"] {
        let doc = match jar.read(name, MAX_TEXT) {
            Ok(Some(b)) => String::from_utf8_lossy(&b).into_owned(),
            Ok(None) => continue,
            Err(e) => return Some(format!("its {name} can't be read ({e})")),
        };
        found = true;
        if name == "paper-plugin.yml" {
            match yaml_top_level(&doc, "bootstrapper") {
                Yaml::Absent => {}
                Yaml::Value(_) => return Some(format!("its {name} has a bootstrapper")),
                Yaml::Unclear => {
                    return Some(format!("Propel can't tell whether its {name} has a bootstrapper"));
                }
            }
        }
        match yaml_top_level(&doc, "load") {
            Yaml::Absent => {}
            Yaml::Unclear => return Some(format!("Propel can't read the load order in its {name}")),
            Yaml::Value(v) if is_startup(&v) => return Some(format!("its {name} says load: {v}")),
            Yaml::Value(_) => {}
        }
    }
    (!found).then(|| "it has no plugin.yml or paper-plugin.yml".to_owned())
}

/// Whether `load: v` enables a plugin before the worlds are there, and before every plugin that doesn't say so.
fn is_startup(v: &str) -> bool {
    let is_word = |c: &char| c.is_alphanumeric() || *c == '_';
    let order: String = unquote(v).chars().filter(is_word).collect();
    order.to_uppercase() == "STARTUP"
}

/// What a plugin's jar says of itself, as far as [`crate::layers`] has to know it. Names are
/// [`plugin_key`]s, but `name` itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginInfo {
    pub name: String,
    pub provides: Vec<String>,
    /// The package of its main class. Empty where that isn't clear.
    pub package: String,
    /// The plugins it is loaded after, whether it needs them or not.
    pub after: Vec<String>,
    /// Those that it wants to be loaded before.
    pub before: Vec<String>,
    /// It is enabled before all that don't say `load: STARTUP` too.
    pub is_early: bool,
    /// What its log lines begin with, where that isn't its name.
    pub prefix: Option<String>,
    /// Why only a starting server can load it.
    pub needs_start: Option<String>,
    /// Paper downloads libraries for it.
    pub has_libraries: bool,
}

/// A plugin's name as the server compares it.
pub fn plugin_key(name: &str) -> String {
    name.replace(' ', "_").to_lowercase()
}

/// The plugin that the jar at `path` is, or why that isn't clear.
pub fn plugin_info(path: &std::path::Path) -> Result<PluginInfo, String> {
    let mut jar = open(path)?;
    let mut doc = |name: &str| -> Result<Option<String>, String> {
        let b = jar.read(name, MAX_TEXT)?;
        Ok(b.map(|b| String::from_utf8_lossy(&b).into_owned()))
    };
    let (paper, bukkit) = (doc("paper-plugin.yml")?, doc("plugin.yml")?);
    // The server reads its name in Paper's, if it has one.
    let (file, main) = match (&paper, &bukkit) {
        (Some(p), _) => ("paper-plugin.yml", p),
        (None, Some(b)) => ("plugin.yml", b),
        (None, None) => return Err("it has no plugin.yml or paper-plugin.yml".into()),
    };
    let Yaml::Value(name) = yaml_top_level(main, "name") else {
        return Err(format!("Propel can't read the name in its {file}"));
    };
    // What Paper takes. In anything else there may be an escape, which this doesn't read.
    let name = unquote(&name).replace(' ', "_");
    let is_usual = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    if name.is_empty() || !name.chars().all(is_usual) {
        return Err(format!("Propel can't read the name in its {file}"));
    }
    let package = match yaml_top_level(main, "main") {
        Yaml::Value(class) => unquote(&class)
            .rsplit_once('.')
            .map(|(package, _)| package.to_owned()),
        _ => None,
    };
    let mut info = PluginInfo {
        name,
        package: package.unwrap_or_default(),
        is_early: matches!(yaml_top_level(main, "load"), Yaml::Value(v) if is_startup(&v)),
        prefix: match yaml_top_level(main, "prefix") {
            Yaml::Value(prefix) => Some(unquote(&prefix).to_owned()),
            _ => None,
        },
        needs_start: world_hook(path),
        ..PluginInfo::default()
    };
    let names = |file: &str, doc: &Option<String>, key: &str| match doc {
        Some(d) => yaml_names(d, key).ok_or_else(|| format!("Propel can't read {key} in its {file}")),
        None => Ok(Vec::new()),
    };
    for key in ["depend", "softdepend"] {
        info.after.extend(names("plugin.yml", &bukkit, key)?);
    }
    info.before = names("plugin.yml", &bukkit, "loadbefore")?;
    // Whom Paper's names, and what else is said there about them: a word too many does no harm.
    for key in ["dependencies", "load-before", "load-after"] {
        info.after.extend(names("paper-plugin.yml", &paper, key)?);
    }
    for (file, doc) in [("plugin.yml", &bukkit), ("paper-plugin.yml", &paper)] {
        info.provides.extend(names(file, doc, "provides")?);
        info.has_libraries |= !names(file, doc, "libraries")?.is_empty();
    }
    // A start loads it as Paper's then, with a plugin.yml beside it too: it finds the classes of no other plugin
    // but those that it names there. A running server takes it for Bukkit's.
    if paper.is_some() {
        info.needs_start
            .get_or_insert("it has a paper-plugin.yml, and only a start loads Paper's plugins".into());
    }
    Ok(info)
}

/// The words in the list, or the map, that is the value of top-level key `key`, as [`plugin_key`]s:
/// none without the key. `None` where they aren't clear.
fn yaml_names(doc: &str, key: &str) -> Option<Vec<String>> {
    let doc = yaml_text(doc);
    if !is_block_mapping(&doc) {
        return None;
    }
    let lines: Vec<&str> = doc.lines().collect();
    let Some((at, value)) = lines
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, l)| Some((i, value_of(l, key)?)))
    else {
        return Some(Vec::new());
    };
    let (mut words, mut open) = (Vec::new(), 0);
    for (i, line) in std::iter::once(value)
        .chain(lines[at + 1..].iter().copied())
        .enumerate()
    {
        // The next key ends it, but not within brackets.
        if i > 0 && open == 0 && !line.is_empty() && !line.starts_with([' ', '\t', '-', '#']) {
            break;
        }
        let line = if line.trim_start().starts_with('#') {
            ""
        } else {
            without_comment(line)
        };
        open += line.matches(['[', '{']).count();
        open = open.saturating_sub(line.matches([']', '}']).count());
        for word in line.split(['[', ']', '{', '}', ',', ':', '"', '\'']) {
            let word = word.trim();
            let word = word.strip_prefix('-').unwrap_or(word).trim_start();
            match word.chars().next() {
                None => {}
                Some(_) if word == "~" || word == "null" => {}
                Some('*' | '&' | '!' | '|' | '>' | '?' | '<') => return None,
                Some(_) => words.push(plugin_key(word)),
            }
        }
    }
    Some(words)
}

/// A YAML scalar without its quotes.
fn unquote(v: &str) -> &str {
    ['"', '\'']
        .iter()
        .find_map(|q| v.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)))
        .unwrap_or(v)
}

/// What a YAML document says for one top-level key.
#[derive(Debug, PartialEq, Eq)]
enum Yaml {
    Absent,
    /// Its plain or quoted scalar, comments stripped.
    Value(String),
    /// Something this reader doesn't follow (a flow or indented document, a value on the next
    /// line or going on there, a tag, an anchor, a block scalar): the caller assumes the worst.
    Unclear,
}

/// `doc` without a byte-order mark, its lines ended by `\n`.
fn yaml_text(doc: &str) -> String {
    let doc = doc.strip_prefix('\u{feff}').unwrap_or(doc);
    doc.replace("\r\n", "\n").replace('\r', "\n")
}

/// Whether a line of YAML says anything.
fn yaml_content(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && !t.starts_with('#') && t != "---"
}

/// Whether `doc` is a block mapping, which starts at column 0. Anything else (flow, indented, a
/// directive) isn't read.
fn is_block_mapping(doc: &str) -> bool {
    !doc.lines()
        .find(|l| yaml_content(l))
        .is_some_and(|l| l.starts_with([' ', '\t', '{', '[', '%', '!', '&', '?']))
}

/// What follows `key:` where `line` is that key's, plain or quoted, at the top level.
fn value_of<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = [key.to_owned(), format!("\"{key}\""), format!("'{key}'")]
        .iter()
        .find_map(|k| line.strip_prefix(k.as_str()))?;
    let v = rest.trim_start_matches([' ', '\t']).strip_prefix(':')?;
    (v.is_empty() || v.starts_with([' ', '\t'])).then_some(v)
}

fn without_comment(line: &str) -> &str {
    match line.find(" #").or_else(|| line.find("\t#")) {
        Some(i) => &line[..i],
        None => line,
    }
}

/// The scalar of top-level key `key` (plain or quoted) in a YAML document (enough for the one
/// flat key read here; a nested key is not top-level). A repeated key is its last value, as
/// SnakeYAML reads it. A BOM and any line ending (`\n`, `\r\n`, `\r`) read as SnakeYAML does.
fn yaml_top_level(doc: &str, key: &str) -> Yaml {
    let doc = yaml_text(doc);
    if !is_block_mapping(&doc) {
        return Yaml::Unclear;
    }
    let lines: Vec<&str> = doc.lines().collect();
    for (i, l) in lines.iter().enumerate().rev() {
        let Some(v) = value_of(l, key) else {
            continue;
        };
        let v = without_comment(v).trim();
        let next = lines[i + 1..].iter().find(|l| yaml_content(l));
        let goes_on = next.is_some_and(|n| n.starts_with([' ', '\t']));
        if v.is_empty() || v.starts_with('#') {
            // `key:` alone is null, unless its value is on the next lines.
            return if goes_on || next.is_some_and(|n| n.starts_with('-')) {
                Yaml::Unclear
            } else {
                Yaml::Absent
            };
        }
        if goes_on || v.starts_with(['!', '&', '*', '|', '>', '{', '[']) {
            return Yaml::Unclear;
        }
        return Yaml::Value(v.to_owned());
    }
    Yaml::Absent
}

/// Whether Folia reads the value as true. Bukkit's `plugin.yml` loader takes
/// `String.valueOf(value).equalsIgnoreCase("true")` over SnakeYAML's YAML 1.1 types, so a plain
/// `yes`/`on` (a boolean `true` there), and any plain or quoted `true` whatever its case, count;
/// `paper-plugin.yml`'s boolean is read alike.
fn yaml_true(v: &str) -> bool {
    let unquoted = ['"', '\'']
        .iter()
        .find_map(|q| v.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)));
    match unquoted {
        Some(s) => s.eq_ignore_ascii_case("true"),
        None => v.eq_ignore_ascii_case("true") || matches!(v, "yes" | "Yes" | "YES" | "on" | "On" | "ON"),
    }
}

#[cfg(test)]
pub(crate) mod tests;
