#![forbid(unsafe_code)]
//! Exercise the actual HK command against a temporary home and synthetic run data.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn hk(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hk"));
    cmd.env_clear()
        .env("HOME", root)
        .env("NO_COLOR", "1")
        .current_dir(root);
    cmd
}

fn output(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn setup(root: &Path) -> PathBuf {
    let runs = root.join("runs");
    let run = runs.join("release-check");
    fs::create_dir_all(run.join("tasks/proof")).unwrap();
    let mut cfg = hsk_tui::Config {
        enabled_sources: vec!["runs".into()],
        ..Default::default()
    };
    cfg.sources.runs_root = runs;
    cfg.sources.private_prefixes = vec!["example-person".into()];
    fs::write(root.join("fixture.toml"), toml::to_string(&cfg).unwrap()).unwrap();
    fs::write(run.join("run.jsonl"),concat!(
        r#"{"seq":1,"type":"run_started","tasks":1,"run_id":"release-check","ts":"2026-12-20T00:00:00.000Z","mode":"leaf","concurrency":1}"#,"\n",
        r#"{"seq":2,"type":"task_finished","task_id":"proof","status":"done","attempt":1,"run_id":"release-check","accepted":false,"ts":"2026-12-20T00:00:00.950Z","wall_ms":950}"#,"\n",
        r#"{"seq":3,"type":"run_finished","run_id":"release-check","done":1,"failed":0,"wall_ms":1250,"ts":"2026-12-20T00:00:01.250Z"}"#,"\n",
    )).unwrap();
    fs::write(run.join("tasks/proof/result.json"),r#"{"task_id":"proof","status":"done","accepted":false,"turns":1,"started_at":"2026-12-20T00:00:00.000Z","ended_at":"2026-12-20T00:00:00.950Z","wall_ms":950,"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#).unwrap();
    run
}

#[test]
fn demo_frames_are_synthetic_and_sized_even_without_an_html_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for args in [&["--once"][..], &[]] {
        let text = output(
            hk(root)
                .args([
                    "tui", "--demo", "--size", "60x16", "--screen", "runs", "--ascii",
                ])
                .args(args),
        );
        assert_eq!(text.lines().count(), 16);
        assert!(
            text.is_ascii() && text.lines().all(|line| line.len() <= 60),
            "{text}"
        );
        assert!(
            text.contains("research") && text.contains("PROGRESS") && text.contains("1/4"),
            "{text}"
        );
    }
    for size in ["0x24", "120x201", "501x80", "axb"] {
        let out = hk(root)
            .args(["tui", "--demo", "--size", size])
            .output()
            .unwrap();
        assert!(!out.status.success());
    }
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn direct_screens_apply_to_pipes_and_explicit_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    setup(root);
    for (screen, marker) in [
        ("runs", "PROGRESS"),
        ("compose", "intent"),
        ("catalogs-boards", "No catalog matches"),
        ("fleet", "NEEDS YOU"),
    ] {
        for args in [&["--once"][..], &[]] {
            let text = output(
                hk(root)
                    .args([
                        "tui",
                        "--config",
                        "fixture.toml",
                        "--size",
                        "80x24",
                        "--screen",
                        screen,
                        "--ascii",
                    ])
                    .args(args),
            );
            assert_eq!(
                text.lines().nth(24),
                Some("Sources (count; Unknown):"),
                "{text}"
            );
            assert!(text.contains(marker), "{text}");
            if screen == "runs" {
                assert!(
                    text.contains("release-check")
                        && text.contains("review")
                        && text.contains("1 rejected"),
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn status_keeps_machine_output_and_distinguishes_acceptance_from_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run = setup(root);
    let status = |args: &[&str]| output(hk(root).arg("status").arg(&run).args(args));
    let tsv = status(&[]);
    assert!(tsv.starts_with("RUN\tTASKS\tCOMPLETED\t"));
    assert_eq!(tsv, status(&["--tsv"]));
    let summary: serde_json::Value = serde_json::from_str(&status(&["--json"])).unwrap();
    assert_eq!(summary["not_accepted"], 1);
    let human = status(&["--pretty"]);
    assert!(
        human.contains("[review needed]") && human.contains("1/1 complete"),
        "{human}"
    );
    assert!(
        human.contains("1 rejected")
            && human.contains("1.250s elapsed")
            && human.contains("p95 950ms"),
        "{human}"
    );
    let incompatible = hk(root)
        .arg("status")
        .arg(&run)
        .args(["--pretty", "--json"])
        .output()
        .unwrap();
    assert!(!incompatible.status.success());
}
