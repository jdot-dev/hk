#![forbid(unsafe_code)]

use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

fn fake(dir: &Path) -> PathBuf {
    let bin = dir.join("fake deck; literal");
    fs::write(
        &bin,
        r#"#!/bin/sh
printf '%s\n' "$JDECK_HSK_RUN_DIR" "$@"
if [ -c /dev/stdin ]; then printf 'char stdin\n'; else cat; fi
exit 23
"#,
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    bin
}

fn run_dir(root: &Path, name: &str, seconds: u64) -> PathBuf {
    let path = root.join(name);
    fs::create_dir_all(&path).unwrap();
    let ledger = fs::File::create(path.join("run.jsonl")).unwrap();
    ledger
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
    path
}

#[test]
fn snapshot_uses_latest_regular_ledger_and_separate_arguments() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("configured");
    let bin = fake(temp.path());
    let config = temp.path().join("tui.toml");
    fs::write(
        &config,
        format!(
            "[sources]\nruns_root = {:?}\nprivate_prefixes = ['legal', 'example-person', '00-x-000', 'sealed']\n",
            root
        ),
    )
    .unwrap();
    run_dir(&root, "Legal-opaque", 99);
    run_dir(&root, "Sealed-opaque", 100);
    run_dir(&root, "a", 3);
    run_dir(&root, "z-older", 1);
    let expected = run_dir(&root, "b; echo literal", 3);
    let outside = run_dir(temp.path(), "outside", 5);
    symlink(&outside, root.join("zzz-outside")).unwrap();
    fs::create_dir(root.join("bad-ledger")).unwrap();
    symlink(outside.join("run.jsonl"), root.join("bad-ledger/run.jsonl")).unwrap();
    fs::create_dir_all(root.join("too-deep/nested")).unwrap();
    fs::write(root.join("too-deep/nested/run.jsonl"), "").unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_hk"))
        .env("HOME", temp.path())
        .env("JDECK_HSK_RUN_DIR", &outside)
        .args(["deck", "--config"])
        .arg(config)
        .args([
            "--snapshot",
            "--width",
            "89",
            "--height",
            "27",
            "--deck-bin",
        ])
        .arg(&bin)
        .stdin(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(23));
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        format!(
            "{}\n--view\nagent\n--snapshot\n--width\n89\n--height\n27\nchar stdin\n",
            expected.canonicalize().unwrap().display()
        )
    );
}

#[test]
fn explicit_run_keeps_interactive_stdin_and_finds_default_binary_on_path() {
    let temp = tempfile::tempdir().unwrap();
    let bin = fake(temp.path());
    symlink(bin, temp.path().join("hk-deck-charm")).unwrap();
    let run = run_dir(temp.path(), "literal $(uname)", 1);
    let paths = std::env::join_paths(
        std::iter::once(temp.path().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hsk"))
        .env("HOME", temp.path())
        .env("PATH", paths)
        .args(["deck", "--run"])
        .arg(&run)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from interactive stdin\n")
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(23));
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        format!(
            "{}\n--view\nagent\nfrom interactive stdin\n",
            run.canonicalize().unwrap().display()
        )
    );
}

#[test]
fn default_root_reports_missing_and_empty_then_selects_a_run() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join(".local/state/hsk/runs");
    let bin = fake(temp.path());
    let open = || {
        Command::new(env!("CARGO_BIN_EXE_hk"))
            .env("HOME", temp.path())
            .args(["deck", "--snapshot", "--deck-bin"])
            .arg(&bin)
            .output()
            .unwrap()
    };
    let missing = open();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains(root.to_str().unwrap()));
    assert!(!temp.path().join(".config/hsk/tui.toml").exists());
    fs::create_dir_all(&root).unwrap();
    let empty = open();
    assert!(!empty.status.success());
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("no run containing a regular run.jsonl")
    );
    let run = run_dir(&root, "latest", 1);
    let ok = open();
    assert_eq!(ok.status.code(), Some(23));
    assert!(
        String::from_utf8_lossy(&ok.stdout)
            .starts_with(run.canonicalize().unwrap().to_str().unwrap())
    );
    let linked = root.join("linked");
    symlink(&run, &linked).unwrap();
    let denied = Command::new(env!("CARGO_BIN_EXE_hk"))
        .env("HOME", temp.path())
        .args(["deck", "--run"])
        .arg(linked)
        .args(["--deck-bin"])
        .arg(&bin)
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("expected a directory"));
}
