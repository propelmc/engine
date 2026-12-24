use super::*;

fn put(home: &Path, files: &[&str]) {
    for f in files {
        let p = home.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "").unwrap();
    }
}

/// All below `home`, sorted.
fn listed(home: &Path) -> Vec<String> {
    let mut v = Vec::new();
    let mut dirs = vec![home.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            v.push(p.strip_prefix(home).unwrap().to_str().unwrap().replace('\\', "/"));
            if p.is_dir() {
                dirs.push(p);
            }
        }
    }
    v.sort();
    v
}

/// What the VM's version left, with `more` in the same home.
fn home(name: &str, more: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join(name);
    put(
        &home,
        &[
            "lima/propel-vm/disk",
            "lima/_config/user",
            "bin/propel",
            "volumes/v",
        ],
    );
    put(&home, &BESIDE);
    put(&home, more);
    (d, home)
}

/// The commands as a shell of the user's runs them, with a `limactl` that records its home and arguments
/// and ends with `status` (`None`: there is none). Its status and what `limactl` got.
#[cfg(unix)]
fn sh(command: &str, limactl: Option<i32>) -> (bool, String) {
    let bin = tempfile::tempdir().unwrap();
    let log = bin.path().join("log");
    if let Some(status) = limactl {
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$LIMA_HOME\" \"$*\" >> '{}'\n[ $1 != delete ] || rm -rf \"$LIMA_HOME/$3\"\nexit {status}\n",
            log.display()
        );
        // One that fails, removes nothing.
        let script = if status == 0 {
            script
        } else {
            script.replace("[ $1 != delete ] ||", "false &&")
        };
        let path = bin.path().join("limactl");
        std::fs::write(&path, script).unwrap();
        propel_core::fsx::chmod(&path, 0o755).unwrap();
    }
    // Never the user's own.
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let out = std::process::Command::new("sh")
        .args(["-c", command])
        .env("PATH", path)
        .output()
        .unwrap();
    (
        out.status.success(),
        std::fs::read_to_string(&log).unwrap_or_default(),
    )
}

#[test]
fn it_is_told_by_its_directory_whatever_the_home_is_called() {
    for (name, quoted) in [("home", false), ("my home", true), ("it's", true)] {
        let (_d, home) = home(name, &[]);
        let old = OldVm::find(&home).unwrap();
        assert_eq!(old.path, home.join("lima").join("propel-vm"));
        let word = old.stop.strip_prefix("LIMA_HOME=").unwrap();
        // (A path of Windows is always quoted.)
        assert!(word.starts_with('\'') == quoted || cfg!(windows), "{word}");
        std::fs::remove_dir_all(&old.path).unwrap();
        assert_eq!(OldVm::find(&home), None);
    }
}

/// Stopped, all of it stays. Deleted, all of it goes, and nothing else.
#[cfg(unix)]
#[test]
fn its_commands_do_what_is_said_of_them() {
    for name in ["home", "my home", "it's"] {
        for limactl in [Some(0), None] {
            let (_d, home) = home(name, &[]);
            let old = OldVm::find(&home).unwrap();
            let lima = home.join("lima");
            let all = listed(&home);
            let asked = |what: &[&str]| match limactl {
                Some(_) => what
                    .iter()
                    .map(|w| format!("{}\n{w}\n", lima.display()))
                    .collect(),
                None => String::new(),
            };
            let stops = [
                "shell --workdir / propel-vm sudo systemctl stop propel.socket propel.service",
                "stop propel-vm",
            ];
            assert_eq!(sh(&old.stop, limactl), (limactl.is_some(), asked(&stops)));
            // The VM runs on when its daemon can't be stopped: that one may still be saving.
            let (ok, got) = sh(&old.stop, Some(1));
            assert!(!ok && got.ends_with("propel.service\n"), "{got}");
            assert_eq!(listed(&home), all);
            assert_eq!(
                sh(&old.delete, limactl),
                (true, asked(&["delete --force propel-vm"]))
            );
            assert_eq!(listed(&home), ["bin", "bin/propel", "volumes", "volumes/v"]);
        }
    }
}

/// Neither a VM that can't be deleted nor what isn't Propel's is touched.
#[cfg(unix)]
#[test]
fn deleting_leaves_all_when_lima_fails_and_what_another_vm_needs() {
    let (_d, home) = home("home", &["lima/mine/lima.yaml"]);
    let old = OldVm::find(&home).unwrap();
    let all = listed(&home);
    let (ok, asked) = sh(&old.delete, Some(1));
    assert!(!ok && asked.ends_with("delete --force propel-vm\n"), "{asked}");
    assert_eq!(listed(&home), all);
    assert!(sh(&old.delete, Some(0)).0);
    assert_eq!(
        listed(&home),
        [
            "bin",
            "bin/propel",
            "lima",
            "lima/_config",
            "lima/_config/user",
            "lima/mine",
            "lima/mine/lima.yaml",
            "volumes",
            "volumes/v"
        ]
    );
    // Nothing is there to go to, nothing is removed.
    std::fs::remove_dir_all(home.join("lima")).unwrap();
    assert!(!sh(&old.delete, Some(0)).0);
}

#[test]
fn what_is_left_beside_it_goes_once_it_is_gone() {
    let (_d, h) = home("home", &[]);
    assert!(tidy(&h).unwrap().is_empty());
    std::fs::remove_dir_all(h.join("lima/propel-vm")).unwrap();
    assert_eq!(
        tidy(&h).unwrap(),
        [h.join("bin/propel-linux-aarch64"), h.join("lima")]
    );
    assert_eq!(listed(&h), ["bin", "bin/propel", "volumes", "volumes/v"]);
    assert!(tidy(&h).unwrap().is_empty());
    // Another VM stays, and so does an empty directory that nothing says is Propel's.
    let (_d, h) = home("home", &["lima/mine/lima.yaml"]);
    std::fs::remove_dir_all(h.join("lima/propel-vm")).unwrap();
    assert_eq!(tidy(&h).unwrap(), BESIDE.map(|p| h.join(p)));
    assert!(h.join("lima/mine/lima.yaml").is_file() && h.join("lima/_config/user").is_file());
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("lima")).unwrap();
    assert!(tidy(d.path()).unwrap().is_empty() && d.path().join("lima").is_dir());
}

/// What deletes worlds is only said with that. The docs have the same commands, for the usual home, and
/// the section that [`DOCS`] names.
#[test]
fn all_that_is_said_of_it_is_in_the_docs() {
    let (_d, home) = home("home", &[]);
    let old = OldVm::find(&home).unwrap();
    let says = old.says();
    let deletes: Vec<_> = says.iter().filter(|l| l.contains("limactl delete")).collect();
    assert_eq!(deletes.len(), 1);
    assert!(
        deletes[0].starts_with("to delete it, with every world and snapshot in it: "),
        "{}",
        deletes[0]
    );
    assert!(says.iter().any(|l| l.ends_with(DOCS)));

    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/developing.md");
    let docs = std::fs::read_to_string(docs).unwrap();
    let (_, anchor) = DOCS.split_once('#').unwrap();
    let section = docs
        .split("\n### ")
        .find(|s| s.lines().next().unwrap().to_lowercase().replace(' ', "-") == anchor)
        .expect("the section DOCS names");
    for command in [stop("~/.propel/lima"), delete("~/.propel/lima")] {
        assert!(
            section.lines().any(|l| l == command),
            "not in the docs: {command}"
        );
    }
}
