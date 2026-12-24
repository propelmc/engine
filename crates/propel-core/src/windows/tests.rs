use super::*;

fn utf16(text: &str, bom: bool) -> Vec<u8> {
    let mut v = if bom { vec![0xFF, 0xFE] } else { Vec::new() };
    v.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    v
}

/// `wsl --list --verbose` on an English Windows: a header, `*` on the default, `\r\n` lines.
const LIST: &str = "  NAME            STATE           VERSION\r\n* Ubuntu-24.04    Running         2\r\n  propel          Stopped         2\r\n  legacy          Stopped         1\r\n";

#[test]
fn output_is_decoded_from_utf16_or_utf8() {
    let want = "  NAME  STATE\r\n";
    assert_eq!(decode_output(&utf16(want, true)), want, "UTF-16LE with a BOM");
    assert_eq!(decode_output(&utf16(want, false)), want, "UTF-16LE without one");
    assert_eq!(decode_output(want.as_bytes()), want, "UTF-8");
    let mut bom8 = vec![0xEF, 0xBB, 0xBF];
    bom8.extend_from_slice("Grüße".as_bytes());
    assert_eq!(decode_output(&bom8), "Grüße");
    assert_eq!(
        decode_output("Grüße".as_bytes()),
        "Grüße",
        "non-ASCII UTF-8 isn't UTF-16"
    );
    assert_eq!(decode_output(&utf16("Wird ausgeführt", false)), "Wird ausgeführt");
    assert_eq!(decode_output(b""), "");
    assert_eq!(decode_output(b"x"), "x", "one byte: no pair to judge");
    assert_eq!(decode_output(b"abc\0"), "abc", "stray NULs dropped");
    // An odd trailing byte of UTF-16 is dropped with the pair it doesn't complete.
    let mut odd = utf16("ok", false);
    odd.push(b'!');
    assert_eq!(decode_output(&odd), "ok");
}

#[test]
fn the_verbose_list_is_read_by_position() {
    let d = parse_list_verbose(&decode_output(&utf16(LIST, false)));
    assert_eq!(d.len(), 3, "{d:?}");
    assert_eq!(
        d[0],
        WslDistro {
            name: "Ubuntu-24.04".into(),
            state: "Running".into(),
            version: 2,
            default: true,
        }
    );
    assert!(d[0].running() && !d[0].stopped());
    assert_eq!((d[1].name.as_str(), d[1].default), ("propel", false));
    assert!(d[1].stopped() && !d[1].running());
    assert_eq!(d[2].version, 1);
    // `\r\r\n` (seen through some consoles) and a localized state of several words.
    let de = "  NAME      STATUS            VERSION\r\r\n* propel    Wird ausgeführt   2\r\r\n";
    let d = parse_list_verbose(de);
    assert_eq!((d[0].state.as_str(), d[0].default), ("Wird ausgeführt", true));
    // No distros: a message, no rows.
    assert!(parse_list_verbose("Windows Subsystem for Linux has no installed distributions.\r\n").is_empty());
    // Not a version (3), too few fields: skipped.
    assert!(parse_list_verbose("  x Running 3\r\n  y 2\r\n\r\n").is_empty());
}

#[test]
fn the_quiet_list_is_names() {
    assert_eq!(
        parse_list_quiet(&decode_output(&utf16("Ubuntu-24.04\r\npropel\r\n\r\n", true))),
        ["Ubuntu-24.04", "propel"]
    );
    assert!(parse_list_quiet("There are no running distributions.\r\n").is_empty());
}

#[test]
fn versions_are_read_in_any_language() {
    assert_eq!(wsl_version("WSL version: 2.3.26.0"), Some((2, 3)));
    assert_eq!(wsl_version("WSL-Version: 2.0.14.0"), Some((2, 0)));
    assert_eq!(wsl_version("Version de WSL : 2.4.4.0"), Some((2, 4)));
    assert_eq!(wsl_version("WSL version: v1.2.5.0"), Some((1, 2)));
    assert_eq!(
        wsl_version("WSL 版本：2.3.26.0"),
        Some((2, 3)),
        "a full-width colon"
    );
    assert_eq!(wsl_version("WSL version 3"), None);
    assert_eq!(wsl_version("Usage: wsl.exe [Argument]"), None);
    assert_eq!(wsl_version(""), None);
    assert_eq!(
        windows_version("\r\nMicrosoft Windows [Version 10.0.22631.4602]\r\n").as_deref(),
        Some("10.0.22631.4602")
    );
    assert_eq!(
        windows_version("Microsoft Windows [Versión 10.0.26100.2605]").as_deref(),
        Some("10.0.26100.2605")
    );
    assert_eq!(windows_version("Microsoft Windows [Version 10.0]"), None);
    assert_eq!(windows_version("Microsoft Windows [Version x.y.z]"), None);
    assert_eq!(windows_version("no brackets"), None);
    assert_eq!(build_of("10.0.22631.4602"), Some(22631));
    assert_eq!(build_of("10.0"), None);
    assert_eq!(build_of("10.0.x"), None);
}

#[test]
fn facts_round_trip_and_collect_runs_anywhere() {
    let f = WinFacts {
        windows_version: Some("10.0.26100.2605".into()),
        arch: "x86_64".into(),
        native_arch: None,
        wsl_exe: true,
        wsl: Some("WSL version: 2.3.26.0".into()),
    };
    let j = serde_json::to_value(&f).unwrap();
    assert_eq!(j.get("native_arch"), None, "skipped when unknown");
    assert_eq!(serde_json::from_value::<WinFacts>(j).unwrap(), f);
    let c = collect();
    assert_eq!(c.arch, std::env::consts::ARCH);
    if cfg!(windows) {
        assert!(c.windows_version.as_deref().and_then(build_of).is_some(), "{c:?}");
        assert_eq!(c.native_arch.as_deref(), Some("x86_64"), "windows-latest");
        assert!(system_exe("wsl.exe").is_absolute(), "never searched for");
    } else {
        assert_eq!(c.windows_version, None, "no `cmd /c ver` here");
        assert_eq!(c.native_arch, None);
        assert_eq!(system_exe("wsl.exe"), std::path::PathBuf::from("wsl.exe"));
    }
    assert_eq!(
        [0x8664, 0xAA64, 0x014C, 0x01C4, 0x1234].map(machine_name),
        ["x86_64", "aarch64", "x86", "arm", "machine 0x1234"]
    );
}

#[test]
fn cjk_utf16_is_still_utf16() {
    // A Chinese `wsl.exe` message without `WSL_UTF8`: mostly non-ASCII, so fewer than half its
    // odd bytes are zero, but its spaces, letters and line end still mark it.
    let text = "适用于 Linux 的 Windows 子系统没有已安装的分发。\r\n";
    assert_eq!(decode_output(&utf16(text, false)), text);
    // UTF-8 with a stray NUL stays UTF-8 (the NUL dropped).
    assert_eq!(decode_output(b"a\0bcdef\n"), "abcdef\n");
}

/// What `wsl.exe` and `cmd /c ver` print on a real Windows (windows-latest, captured verbatim by
/// windows.yml): UTF-16LE without a BOM unless `WSL_UTF8=1`, `\r\n` lines.
fn golden(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/wsl")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

#[test]
fn parses_real_wsl_exe_output() {
    // `wsl --version`: the first line is what `collect` keeps and the doctor checks.
    let version = decode_output(&golden("version.bin"));
    let first = version.lines().map(str::trim).find(|l| !l.is_empty());
    assert_eq!(first, Some("WSL version: 3.0.5.0"));
    assert_eq!(wsl_version(first.unwrap()), Some((3, 0)));
    assert!(version.contains("Kernel version: 6.18.58.1-1\r\n"), "{version:?}");

    // `wsl --list --verbose` with no distro (it exits non-zero): the message is no distro, in
    // either encoding.
    let none = decode_output(&golden("list-verbose-no-distros.bin"));
    assert!(none.starts_with("Windows Subsystem for Linux has no installed distributions.\r\n"));
    assert_eq!(none, decode_output(&golden("list-verbose-no-distros-utf8.bin")));
    assert_eq!(parse_list_verbose(&none), vec![]);
    assert!(parse_list_quiet(&none).is_empty());

    // `wsl --list --verbose` with a distro (a WSL 1 import: hosted runners have no WSL 2, and
    // the listing is the same), stopped then running, in UTF-16LE and with `WSL_UTF8=1`.
    for (name, state) in [("stopped", "Stopped"), ("running", "Running")] {
        let text = decode_output(&golden(&format!("list-verbose-{name}.bin")));
        assert_eq!(
            text,
            decode_output(&golden(&format!("list-verbose-{name}-utf8.bin")))
        );
        assert_eq!(
            parse_list_verbose(&text),
            [WslDistro {
                name: "capture".into(),
                state: state.into(),
                version: 1,
                default: true,
            }],
            "{text:?}"
        );
    }
    // `--list --quiet` and `--list --running --quiet` (empty, exit 0, when nothing runs).
    assert_eq!(
        parse_list_quiet(&decode_output(&golden("list-quiet.bin"))),
        ["capture"]
    );
    assert_eq!(
        parse_list_quiet(&decode_output(&golden("list-running-quiet.bin"))),
        ["capture"]
    );
    assert!(parse_list_quiet(&decode_output(&golden("list-running-quiet-none.bin"))).is_empty());

    // `cmd /c ver`.
    let ver = windows_version(&decode_output(&golden("cmd-ver.bin")));
    assert_eq!(ver.as_deref(), Some("10.0.26100.33828"));
    assert_eq!(build_of(ver.as_deref().unwrap()), Some(26100));
    // Without `cmd`, `wsl --version`'s last line says the same (not DXCore's `10.0.26100.1-…`).
    assert_eq!(windows_version_from_wsl(&version), ver);
    assert_eq!(windows_version_from_wsl("Kernel version: 6.6.87.2-1\r\n"), None);
}
