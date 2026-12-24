use super::*;
use std::io::{Cursor, Write};

/// A minimal zip writer for tests: `(name, content, deflate)` entries.
pub(crate) fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, body, deflate) in entries {
        let data = if *deflate {
            let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(body).unwrap();
            e.finish().unwrap()
        } else {
            body.to_vec()
        };
        let mut crc = flate2::Crc::new();
        crc.update(body);
        let method: u16 = if *deflate { 8 } else { 0 };
        let offset = out.len() as u32;
        let n = name.len() as u16;
        out.extend(LFH.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(method.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(crc.sum().to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(n.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(&data);
        cd.extend(CDH.to_le_bytes());
        cd.extend(20u16.to_le_bytes());
        cd.extend(20u16.to_le_bytes());
        cd.extend(0u16.to_le_bytes());
        cd.extend(method.to_le_bytes());
        cd.extend([0u8; 4]);
        cd.extend(crc.sum().to_le_bytes());
        cd.extend((data.len() as u32).to_le_bytes());
        cd.extend((body.len() as u32).to_le_bytes());
        cd.extend(n.to_le_bytes());
        cd.extend([0u8; 12]);
        cd.extend(offset.to_le_bytes());
        cd.extend(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    out.extend(&cd);
    out.extend(EOCD.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend((entries.len() as u16).to_le_bytes());
    out.extend((entries.len() as u16).to_le_bytes());
    out.extend((cd.len() as u32).to_le_bytes());
    out.extend(cd_off.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

pub(crate) fn write_jar(
    dir: &std::path::Path,
    name: &str,
    entries: &[(&str, &[u8], bool)],
) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, zip(entries)).unwrap();
    p
}

/// A real Paperclip's download context (Paper 26.3 build 273).
pub(crate) const CONTEXT: &str = "d052f14d7a173734fba553711e5b570162e2f2a313267ee31a21b975a679be64\thttps://piston-data.mojang.com/v1/objects/33680f5f2ac32864d6d7cf5e56a705fdb3e05f4c/server.jar\tmojang_26.3.jar\n";

#[test]
fn reads_stored_and_deflated_entries_and_checks_them() {
    let big = "x".repeat(10_000);
    let bytes = zip(&[
        ("a.txt", b"hello", false),
        ("META-INF/download-context", CONTEXT.as_bytes(), true),
        ("big", big.as_bytes(), true),
    ]);
    let mut j = Jar::open(Cursor::new(bytes.clone())).unwrap();
    assert_eq!(
        j.names().collect::<Vec<_>>(),
        ["a.txt", "META-INF/download-context", "big"]
    );
    assert_eq!(j.read("a.txt", 100).unwrap().unwrap(), b"hello");
    assert_eq!(j.read("big", 10_000).unwrap().unwrap().len(), 10_000);
    assert!(j.read("big", 9_999).unwrap_err().contains("more than"));
    assert!(j.read("missing", 1).unwrap().is_none());
    // A flipped data byte fails the CRC.
    let mut bad = bytes.clone();
    let at = bad.windows(5).position(|w| w == b"hello").unwrap();
    bad[at] = b'j';
    let mut j = Jar::open(Cursor::new(bad)).unwrap();
    assert!(j.read("a.txt", 100).unwrap_err().contains("CRC"));
}

#[test]
fn refuses_what_it_cannot_read() {
    assert!(
        Jar::open(Cursor::new(b"not a zip at all, just text".to_vec()))
            .unwrap_err()
            .contains("not a zip")
    );
    assert!(
        Jar::open(Cursor::new(Vec::new()))
            .unwrap_err()
            .contains("not a zip")
    );
    // zip64 marker.
    let mut z = zip(&[("a", b"1", false)]);
    let n = z.len();
    z[n - 12..n - 8].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
    assert!(Jar::open(Cursor::new(z)).unwrap_err().contains("zip64"));
    // A directory offset past the end.
    let mut z = zip(&[("a", b"1", false)]);
    let n = z.len();
    z[n - 6..n - 2].copy_from_slice(&0x00ff_ffffu32.to_le_bytes());
    assert!(Jar::open(Cursor::new(z)).unwrap_err().contains("outside"));
    // A corrupt directory entry.
    let mut z = zip(&[("a", b"1", false)]);
    let cd = z.windows(4).position(|w| w == CDH.to_le_bytes()).unwrap();
    z[cd] = 0;
    assert!(Jar::open(Cursor::new(z)).unwrap_err().contains("corrupt central"));
    // Unknown method, encryption, a bad local header.
    let base = zip(&[("a", b"1", false)]);
    let cd = base.windows(4).position(|w| w == CDH.to_le_bytes()).unwrap();
    let mut m = base.clone();
    m[cd + 10] = 12;
    assert!(
        Jar::open(Cursor::new(m))
            .unwrap()
            .read("a", 9)
            .unwrap_err()
            .contains("method 12")
    );
    let mut e = base.clone();
    e[cd + 8] = 1;
    assert!(
        Jar::open(Cursor::new(e))
            .unwrap()
            .read("a", 9)
            .unwrap_err()
            .contains("encrypted")
    );
    let mut l = base.clone();
    l[0] = 0;
    assert!(
        Jar::open(Cursor::new(l))
            .unwrap()
            .read("a", 9)
            .unwrap_err()
            .contains("local header")
    );
    // Two entries by the name read: Java may read the other one.
    let twice = zip(&[
        ("plugin.yml", b"a", false),
        ("x", b"", false),
        ("plugin.yml", b"b", true),
    ]);
    let mut j = Jar::open(Cursor::new(twice)).unwrap();
    assert!(
        j.read("plugin.yml", 9)
            .unwrap_err()
            .contains("more than one entry")
    );
    assert_eq!(j.read("x", 9).unwrap(), Some(Vec::new()));
    // A size the data doesn't have.
    let mut s = base;
    s[cd + 24] = 2;
    assert!(
        Jar::open(Cursor::new(s))
            .unwrap()
            .read("a", 9)
            .unwrap_err()
            .contains("the directory says 2")
    );
}

#[test]
fn parses_a_real_paperclip_download_context() {
    let c = parse_download_context(CONTEXT).unwrap();
    assert_eq!(
        c.sha256.to_string(),
        "d052f14d7a173734fba553711e5b570162e2f2a313267ee31a21b975a679be64"
    );
    assert_eq!(c.file, "mojang_26.3.jar");
    assert!(c.url.ends_with("/server.jar"));
    for bad in [
        "",
        "a\tb",
        "zz\thttps://x/y\tf.jar",
        &CONTEXT.replace("https", "http"),
        &CONTEXT.replace("mojang_26.3.jar", "../x"),
    ] {
        assert!(parse_download_context(bad).is_err(), "{bad:?}");
    }
    let dir = tempfile::tempdir().unwrap();
    let p = write_jar(
        dir.path(),
        "paper.jar",
        &[(DOWNLOAD_CONTEXT, CONTEXT.as_bytes(), true)],
    );
    assert_eq!(download_context(&p).unwrap(), Some(c));
    let q = write_jar(dir.path(), "plain.jar", &[("x", b"", false)]);
    assert_eq!(download_context(&q).unwrap(), None);
    assert!(download_context(&dir.path().join("none.jar")).is_err());
}

#[test]
fn parses_the_bundlers_lists() {
    let h = "ab".repeat(32);
    let libs = format!("{h}\tcom.google.guava:guava:33.0\tcom/google/guava/guava/33.0/guava-33.0.jar\n\n");
    let vers = format!("{h}\t26.3\t26.3/server-26.3.jar\n");
    let dir = tempfile::tempdir().unwrap();
    let p = write_jar(
        dir.path(),
        "server.jar",
        &[
            (LIBRARIES_LIST, libs.as_bytes(), true),
            (VERSIONS_LIST, vers.as_bytes(), false),
        ],
    );
    let (l, v) = bundled(&p).unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].path, "com/google/guava/guava/33.0/guava-33.0.jar");
    assert_eq!(v[0].id, "26.3");
    assert!(parse_bundled("x\ty", "l").unwrap_err().contains("expected"));
    assert!(
        parse_bundled("x\ty\tz", "l")
            .unwrap_err()
            .contains("not a sha256")
    );
    let q = write_jar(dir.path(), "q.jar", &[(LIBRARIES_LIST, libs.as_bytes(), true)]);
    assert!(bundled(&q).unwrap_err().contains("versions.list"));
}

#[test]
fn folia_supported_reads_true_as_folia_does() {
    let dir = tempfile::tempdir().unwrap();
    let jar =
        |name: &str, file: &str, yml: &str| write_jar(dir.path(), name, &[(file, yml.as_bytes(), true)]);
    // Folia: `String.valueOf(value).equalsIgnoreCase("true")` over SnakeYAML's YAML 1.1 types.
    let ok = [
        "name: A\nfolia-supported: true\n",
        "folia-supported: True # yes\nname: A\n",
        "folia-supported:   TRUE",
        "folia-supported: tRuE\n",
        "folia-supported: \"true\"\n",
        "folia-supported: 'TRUE'\n",
        "folia-supported: yes\n",
        "folia-supported: On\n",
        "\"folia-supported\": true\n",
        "'folia-supported' : true\n",
        // A repeated key is its last value.
        "folia-supported: false\nfolia-supported: true\n",
    ];
    for (i, y) in ok.iter().enumerate() {
        folia_supported(&jar(&format!("ok{i}.jar"), "plugin.yml", y))
            .unwrap_or_else(|e| panic!("{y:?}: {e}"));
    }
    folia_supported(&jar("pp.jar", "paper-plugin.yml", "folia-supported: \"true\"\n")).unwrap();
    let bad = [
        ("name: A\n", "does not declare"),
        ("folia-supported: false\n", "says folia-supported: false"),
        (
            "folia-supported: true\nfolia-supported: no\n",
            "says folia-supported: no",
        ),
        ("folia-supported: \"yes\"\n", "says folia-supported: \"yes\""),
        ("folia-supported: y\n", "says folia-supported: y"),
        ("folia-supported: YeS\n", "says folia-supported: YeS"),
        ("folia-supported: \"true\n", "says folia-supported: \"true"),
        ("folia-supported: 1\n", "says folia-supported: 1"),
        ("  folia-supported: true\n", "can't read folia-supported"),
        ("# folia-supported: true\n", "does not declare"),
        ("folia-supported: # true\n", "does not declare"),
        ("folia-supported: true\nfolia-supported:\n", "does not declare"),
        ("folia-supported:true\n", "does not declare"),
        ("folia-supported-x: true\n", "does not declare"),
        ("x:\n  folia-supported: true\n", "does not declare"),
    ];
    for (i, (y, needle)) in bad.iter().enumerate() {
        let e = folia_supported(&jar(&format!("bad{i}.jar"), "plugin.yml", y)).unwrap_err();
        assert!(e.contains(needle), "{y:?}: {e}");
    }
    // paper-plugin.yml wins over plugin.yml.
    let both = write_jar(
        dir.path(),
        "both.jar",
        &[
            ("plugin.yml", b"folia-supported: true\n", false),
            ("paper-plugin.yml", b"name: x\n", false),
        ],
    );
    assert!(folia_supported(&both).unwrap_err().contains("paper-plugin.yml"));
    let none = write_jar(dir.path(), "none.jar", &[("x", b"", false)]);
    assert!(folia_supported(&none).unwrap_err().contains("no plugin.yml"));
}

#[test]
fn world_hook_finds_startup_plugins_and_bootstrappers() {
    let dir = tempfile::tempdir().unwrap();
    let jar = |name: &str, files: &[(&str, &str)]| {
        let e: Vec<(&str, &[u8], bool)> = files.iter().map(|(n, b)| (*n, b.as_bytes(), true)).collect();
        write_jar(dir.path(), name, &e)
    };
    let none = [
        jar("a.jar", &[("plugin.yml", "name: A\nmain: a.A\n")]),
        jar("b.jar", &[("plugin.yml", "name: B\nload: POSTWORLD\n")]),
        jar("c.jar", &[("paper-plugin.yml", "name: C\nload: \"POSTWORLD\"\n")]),
        // A nested key is not the plugin's load order.
        jar(
            "d.jar",
            &[("plugin.yml", "name: D\ncommands:\n  load: STARTUP\n")],
        ),
        // `load:` alone is null (POSTWORLD); a BOM and CRLF read as SnakeYAML reads them.
        jar("d2.jar", &[("plugin.yml", "load:\nname: D2\n")]),
        jar(
            "d3.jar",
            &[("plugin.yml", "\u{feff}name: D3\r\nload: POSTWORLD\r\n")],
        ),
        jar(
            "d4.jar",
            &[("paper-plugin.yml", "---\n# c\nname: D4\nbootstrapper:\n")],
        ),
    ];
    for j in &none {
        assert_eq!(world_hook(j), None, "{}", j.display());
    }
    let hooked = [
        (
            jar("e.jar", &[("plugin.yml", "load: STARTUP\n")]),
            "says load: STARTUP",
        ),
        (
            jar("f.jar", &[("plugin.yml", "load: 'start-up'\n")]),
            "says load: 'start-up'",
        ),
        (
            jar("g.jar", &[("plugin.yml", "load: startup # early\n")]),
            "says load: startup",
        ),
        (
            jar(
                "h.jar",
                &[("paper-plugin.yml", "name: H\nbootstrapper: h.Boot\n")],
            ),
            "has a bootstrapper",
        ),
        (
            jar(
                "i.jar",
                &[
                    ("paper-plugin.yml", "load: STARTUP\n"),
                    ("plugin.yml", "name: I\n"),
                ],
            ),
            "paper-plugin.yml says load",
        ),
        (
            jar(
                "j.jar",
                &[
                    ("paper-plugin.yml", "name: J\n"),
                    ("plugin.yml", "load: STARTUP\n"),
                ],
            ),
            "plugin.yml says load",
        ),
        (jar("k.jar", &[("x.txt", "")]), "no plugin.yml"),
        // What this reader doesn't follow is assumed to say STARTUP.
        (
            jar("l.jar", &[("plugin.yml", "name: L\nload:\n  STARTUP\n")]),
            "can't read the load order",
        ),
        (
            jar("m.jar", &[("plugin.yml", "{name: M, load: STARTUP}\n")]),
            "can't read the load order",
        ),
        (
            jar("n.jar", &[("plugin.yml", "  name: N\n  load: STARTUP\n")]),
            "can't read the load order",
        ),
        (
            jar("o.jar", &[("plugin.yml", "load: !!str STARTUP\n")]),
            "can't read the load order",
        ),
        (
            jar("p.jar", &[("plugin.yml", "\u{feff}load: STARTUP\n")]),
            "says load: STARTUP",
        ),
        (
            jar("q.jar", &[("plugin.yml", "name: Q\rload: STARTUP\r")]),
            "says load: STARTUP",
        ),
        (
            jar("r.jar", &[("plugin.yml", "load : STARTUP\t# early\n")]),
            "says load: STARTUP",
        ),
        (
            jar(
                "s.jar",
                &[("paper-plugin.yml", "name: S\nbootstrapper:\n  s.Boot\n")],
            ),
            "can't tell whether its paper-plugin.yml has a bootstrapper",
        ),
    ];
    for (j, want) in &hooked {
        let why = world_hook(j).unwrap_or_else(|| panic!("{}", j.display()));
        assert!(why.contains(want), "{want}: {why}");
    }
    let garbage = dir.path().join("z.jar");
    std::fs::write(&garbage, b"not a zip").unwrap();
    assert!(world_hook(&garbage).unwrap().contains("can't be read"));
    let dup = write_jar(
        dir.path(),
        "dup.jar",
        &[("plugin.yml", b"a", false), ("plugin.yml", b"b", false)],
    );
    assert!(world_hook(&dup).unwrap().contains("plugin.yml can't be read"));
}

#[test]
fn paperclip_lists_paths_and_manifest() {
    assert!(plain_rel_path("26.3/paper-26.3.jar"));
    assert!(plain_rel_path("org/a/a-1.0+b.jar"));
    for bad in ["", "/abs", "a//b", "./a", "a/..", "a/b c", "a\\b", "a:b", "ä"] {
        assert!(!plain_rel_path(bad), "{bad:?}");
    }
    assert_eq!(
        parse_main_class(" org.bukkit.craftbukkit.Main\n").unwrap(),
        "org.bukkit.craftbukkit.Main"
    );
    for bad in ["", "a..b", "1a", "a b", "a/b", &"a".repeat(600)] {
        assert!(parse_main_class(bad).is_err(), "{bad:?}");
    }
    // Paper 26.3 build 277's patches.list, verbatim.
    let real = "versions\ta362163eec5d1612d520772bc16e5b39c09e3b234fdc045f56bf544284ee8ae6\t23d4cc5d62184e691d72f355a7699c5e38ba4b0003acd08bc1c2e422b0509738\tc4f91a9eda417d8c2ea72130ca97caa43e4bbc8149fb83e20f8969ce810637f0\t26.3/server-26.3.jar\t26.3/server-26.3.jar.patch\t26.3/paper-26.3.jar\n";
    let p = parse_patches(real).unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].location, "versions");
    assert_eq!(p[0].original, "26.3/server-26.3.jar");
    assert_eq!(p[0].patch, "26.3/server-26.3.jar.patch");
    assert_eq!(p[0].output, "26.3/paper-26.3.jar");
    assert_eq!(
        p[0].output_sha256.to_string(),
        "c4f91a9eda417d8c2ea72130ca97caa43e4bbc8149fb83e20f8969ce810637f0"
    );
    assert_eq!(parse_patches("\n").unwrap(), vec![]);
    let sha = "a362163eec5d1612d520772bc16e5b39c09e3b234fdc045f56bf544284ee8ae6";
    for (bad, want) in [
        ("versions\ta\tb", "7 tab-separated"),
        (
            &format!("other\t{sha}\t{sha}\t{sha}\ta\tb\tc") as &str,
            "unknown location",
        ),
        (&format!("versions\tzz\t{sha}\t{sha}\ta\tb\tc"), "not a sha256"),
        (
            &format!("versions\t{sha}\t{sha}\t{sha}\t../a\tb\tc"),
            "plain relative",
        ),
    ] {
        let e = parse_patches(bad).unwrap_err();
        assert!(e.contains(want), "{want}: {e}");
    }
    // Paper 26.3 build 277's MANIFEST.MF, verbatim.
    let mf = "Manifest-Version: 1.0\r\nMain-Class: io.papermc.paperclip.Main\r\nEnable-Native-Access: ALL-UNNAMED\r\n\r\n";
    assert_eq!(
        manifest_attribute(mf, "enable-native-access").as_deref(),
        Some("ALL-UNNAMED")
    );
    assert_eq!(manifest_attribute(mf, "Absent"), None);
    // Continuation lines join; a later section isn't the main one.
    let wrapped = "Main-Class: org.ex\n ample.Main\n\nName: x\nEnable-Native-Access: ALL-UNNAMED\n";
    assert_eq!(
        manifest_attribute(wrapped, "Main-Class").as_deref(),
        Some("org.example.Main")
    );
    assert_eq!(manifest_attribute(wrapped, "Enable-Native-Access"), None);
}

#[test]
fn copy_streams_an_entry_and_checks_it() {
    let big = vec![7u8; 300_000];
    let bytes = zip(&[("big", &big, true), ("s", b"stored", false)]);
    let mut j = Jar::open(Cursor::new(bytes)).unwrap();
    assert!(j.contains("big") && !j.contains("nope"));
    let mut out = Vec::new();
    assert_eq!(j.copy("big", 1 << 20, &mut out).unwrap(), Some(300_000));
    assert_eq!(out, big);
    let mut out = Vec::new();
    assert_eq!(j.copy("nope", 10, &mut out).unwrap(), None);
    assert!(
        j.copy("big", 10, &mut out)
            .unwrap_err()
            .contains("more than the 10")
    );
}

#[test]
fn a_plugin_says_whom_it_needs_and_whether_it_needs_a_start() {
    let dir = tempfile::tempdir().unwrap();
    let info = |files: &[(&str, &str)]| {
        let e: Vec<(&str, &[u8], bool)> = files.iter().map(|(n, b)| (*n, b.as_bytes(), true)).collect();
        plugin_info(&write_jar(dir.path(), "x.jar", &e))
    };
    let yml = "\u{feff}name: \"My Plugin\"\r\nversion: 1\r\nload: postworld\r\nprefix: 'My' # short\r\ndepend: [Vault, 'Luck Perms'] # both\r\n\
               softdepend:\r\n- WorldEdit\r\n  # not Chunky\r\n- \"ProtocolLib\" # maybe\r\n\r\n\
               loadbefore: [\r\n  A,\r\nB\r\n]\r\nprovides:\r\n  - Old\r\nlibraries: null\r\ncommands:\r\n  x: {}\r\n";
    let words = |w: &[&str]| w.iter().map(|&w| w.to_owned()).collect::<Vec<_>>();
    assert_eq!(
        info(&[("plugin.yml", yml)]),
        Ok(PluginInfo {
            name: "My_Plugin".into(),
            provides: words(&["old"]),
            after: words(&["vault", "luck_perms", "worldedit", "protocollib"]),
            before: words(&["a", "b"]),
            is_early: false,
            prefix: Some("My".into()),
            needs_start: None,
            has_libraries: false,
            package: String::new(),
        })
    );

    let package = |main: &str| {
        info(&[("plugin.yml", &format!("name: P\nmain: {main}\n"))])
            .unwrap()
            .package
    };
    assert_eq!(package("'net.essentialsx.Main'"), "net.essentialsx");
    assert_eq!((package("Main"), package("|")), (String::new(), String::new()));

    // A Paper plugin: the server knows it by that name.
    let paper = "name: P\nloader: p.L\ndependencies:\n  server:\n    Vault:\n      load: BEFORE\n";
    let p = info(&[
        ("paper-plugin.yml", paper),
        ("plugin.yml", "name: Q\nlibraries:\n- a:b:1\n"),
    ])
    .unwrap();
    assert_eq!(p.name, "P");
    assert!(p.after.contains(&"vault".into()), "{p:?}");
    let papers = "it has a paper-plugin.yml, and only a start";
    assert!(p.has_libraries && p.needs_start.unwrap().starts_with(papers));
    for (files, why) in [
        (&[("paper-plugin.yml", "name: P\n")][..], papers),
        // One for each kind of server: Paper reads its own.
        (
            &[("paper-plugin.yml", "name: P\n"), ("plugin.yml", "name: P\n")],
            papers,
        ),
        (
            &[
                ("paper-plugin.yml", "name: P\nbootstrapper: p.B\n"),
                ("plugin.yml", "name: P\nlibraries: []\nsoftdepend: ~\n"),
            ],
            "a bootstrapper",
        ),
        (&[("plugin.yml", "name: P\nload: STARTUP\n")], "load: STARTUP"),
    ] {
        let p = info(files).unwrap();
        assert!(p.needs_start.as_ref().unwrap().contains(why), "{p:?}");
        assert_eq!((p.is_early, p.prefix), (why.contains("STARTUP"), None));
        assert_eq!((p.after, p.has_libraries), (vec![], false));
    }

    for (files, why) in [
        (&[("a.txt", "")][..], "no plugin.yml"),
        (&[("plugin.yml", "main: a.A\n")], "the name in its plugin.yml"),
        (&[("plugin.yml", "{name: A, depend: [B]}\n")], "the name"),
        // One that goes on, and an escape.
        (&[("plugin.yml", "name: My\n  Plugin\nmain: a.A\n")], "the name"),
        (&[("plugin.yml", "name: \"My\\u0050lugin\"\n")], "the name"),
        (&[("plugin.yml", "name: \"\"\n")], "the name"),
        (
            &[("plugin.yml", "name: A\ndepend: *all\n")],
            "depend in its plugin.yml",
        ),
        (
            &[("plugin.yml", "name: A\nlibraries: !!seq []\n")],
            "libraries in its plugin.yml",
        ),
    ] {
        let e = info(files).unwrap_err();
        assert!(e.contains(why), "{e}");
    }
    assert!(plugin_info(&dir.path().join("gone.jar")).is_err());
}
