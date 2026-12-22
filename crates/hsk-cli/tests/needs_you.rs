#![forbid(unsafe_code)]
//! The real `hsk tui --screen needs-you` entry points against synthetic fixtures only.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

const HOUR: u64 = 3_600_000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Writes a TUI config that enables only `sources` and points every path into `root`.
fn config(root: &Path, sources: &[&str], runs_root: &Path) -> std::path::PathBuf {
    let mut config = hsk_tui::Config {
        enabled_sources: sources.iter().map(|s| (*s).to_owned()).collect(),
        once_wait_ms: 10_000,
        ..Default::default()
    };
    config.sources.runs_root = runs_root.to_path_buf();
    config.sources.hermes_home = root.join("hermes");
    // Synthetic owner prefix; no personal identifier is a compiled default.
    config.sources.private_prefixes = vec!["example-person".into()];
    config.env_files.clear();
    let path = root.join("tui.toml");
    fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    path
}

fn ledger(root: &Path) -> std::path::PathBuf {
    let runs = root.join("runs");
    let run = runs.join("needs-cli");
    fs::create_dir_all(run.join("tasks/review-old")).unwrap();
    let now = now_ms();
    let ts = |hours: u64| now - hours * HOUR;
    let lines = [
        format!(
            r#"{{"type":"run_started","run_id":"needs-cli","tasks":5,"concurrency":1,"mode":"inproc","ts":{}}}"#,
            ts(8)
        ),
        format!(
            r#"{{"type":"task_finished","task_id":"review-new","attempt":1,"status":"done","accepted":false,"wall_ms":1,"ts":{}}}"#,
            ts(1)
        ),
        r#"{"type":"task_finished","task_id":"review-undated","attempt":1,"status":"done","accepted":false,"wall_ms":1}"#.to_string(),
        format!(
            r#"{{"type":"task_finished","task_id":"review-old","attempt":1,"status":"done","accepted":false,"wall_ms":1,"ts":{}}}"#,
            ts(6)
        ),
        format!(
            r#"{{"type":"task_finished","task_id":"crashed","attempt":1,"status":"failed","wall_ms":1,"ts":{}}}"#,
            ts(2)
        ),
        format!(r#"{{"type":"task_blocked","task_id":"deps","ts":{}}}"#, ts(3)),
    ];
    fs::write(run.join("run.jsonl"), lines.join("\n") + "\n").unwrap();
    fs::write(
        run.join("tasks/review-old/acceptance.json"),
        r#"{"passed":false,"checks":[{"kind":"contains","passed":false,"reasons":["missing \u001b[31mcitation"]}]}"#,
    )
    .unwrap();
    runs
}

fn hsk(args: &[&str], config: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hsk"))
        .args(["tui", "--config"])
        .arg(config)
        .args(args)
        .env_remove("TMUX")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "exit {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn screen_needs_you_once_lists_only_explicit_reviews_newest_first() {
    let temp = tempfile::tempdir().unwrap();
    let runs = ledger(temp.path());
    let path = config(temp.path(), &["runs"], &runs);
    let text = stdout(&hsk(&["--once", "--screen", "needs-you"], &path));
    assert!(text.contains("5 Needs you"), "{text}");
    assert!(
        text.contains("Needs you: 3 need you; 1/1 enabled sources observed."),
        "{text}"
    );
    let listed: Vec<&str> = text.lines().filter(|l| l.starts_with("- ")).collect();
    assert_eq!(
        listed,
        [
            "- 1h ago  hsk task: review-new -- not accepted: acceptance check failed",
            "- 6h ago  hsk task: review-old -- not accepted: missing [31mcitation",
            "- unknown  hsk task: review-undated -- not accepted: acceptance check failed",
        ],
        "{text}"
    );
    assert!(!text.contains('\u{1b}'));
    for noise in [
        "crashed",
        "deps",
        "supervisor died",
        "waiting on dependencies",
    ] {
        assert!(!text.contains(noise), "{noise} leaked: {text}");
    }
    // Non-TTY output without --once takes the same one-shot path.
    let piped = stdout(&hsk(&["--screen", "needs-you"], &path));
    assert!(piped.contains("Needs you: 3 need you"), "{piped}");
}

#[test]
fn screen_needs_you_reports_unavailable_source_instead_of_nothing_needed() {
    let temp = tempfile::tempdir().unwrap();
    // A regular file where the runs directory should be makes the runs source fail to read.
    let runs = temp.path().join("not-a-directory");
    fs::write(&runs, "synthetic").unwrap();
    let path = config(temp.path(), &["runs"], &runs);
    let text = stdout(&hsk(&["--once", "--screen", "needs-you"], &path));
    assert!(
        text.contains("Needs you: No attention found, but coverage is incomplete (0/1 enabled sources observed; runs unavailable)."),
        "{text}"
    );
    assert!(text.contains("runs: unavailable ("), "{text}");
    assert!(text.contains("never observed"), "{text}");
    assert!(!text.contains("Nothing needs you"), "{text}");
    assert!(!text.contains("Nothing is waiting on you"), "{text}");

    let empty = temp.path().join("empty-runs");
    fs::create_dir_all(&empty).unwrap();
    let path = config(temp.path(), &["runs"], &empty);
    let text = stdout(&hsk(&["--once", "--screen", "needs-you"], &path));
    assert!(
        text.contains("Needs you: Nothing needs you; 1/1 enabled sources observed."),
        "{text}"
    );
}

#[test]
fn default_screen_once_output_is_the_fleet_frame() {
    let temp = tempfile::tempdir().unwrap();
    let runs = ledger(temp.path());
    let path = config(temp.path(), &["runs"], &runs);
    for args in [&["--once"][..], &["--once", "--screen", "fleet"][..]] {
        let text = stdout(&hsk(args, &path));
        assert!(text.contains("1 Fleet"), "{text}");
        assert!(text.contains("Sources (count; Unknown):"), "{text}");
        assert!(!text.contains("Needs you:"), "{text}");
        // The header tab and its count are drawn on every screen.
        assert!(text.contains("5 Needs you 3"), "{text}");
    }
    let bad = hsk(&["--once", "--screen", "needs-me"], &path);
    assert!(!bad.status.success());
}

#[test]
fn needs_you_demo_snapshot_html_renders_the_screen() {
    let temp = tempfile::tempdir().unwrap();
    let html_path = temp.path().join("needs.html");
    let output = Command::new(env!("CARGO_BIN_EXE_hsk"))
        .args(["tui", "--demo", "--snapshot-html"])
        .arg(&html_path)
        .args(["--screen", "needs-you", "--size", "120x36", "--ascii"])
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let html = fs::read_to_string(html_path).unwrap();
    assert!(html.starts_with("<!doctype html>"));
    let text: String = html
        .split("<span")
        .filter_map(|s| s.split_once('>').map(|(_, rest)| rest))
        .filter_map(|s| s.split("</span>").next())
        .collect();
    assert!(text.contains("Needs you"), "{text}");
    assert!(text.contains("Sources"), "{text}");
}

#[test]
fn needs_you_uses_observed_cron_status_and_distinguishes_unavailable_source() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let config = config(root, &["cron"], &root.join("runs"));
    let cron = root.join("hermes/cron");
    fs::create_dir_all(&cron).unwrap();
    fs::write(cron.join("jobs.json"),r#"{"jobs":[{"id":"f","name":"Fixture failing job","enabled":true,"last_status":"error","last_error":"fixture dependency failed"},{"id":"r","name":"Recovered job","enabled":true,"last_status":"ok","last_error":"old failure"}]}"#).unwrap();
    let out = stdout(&hsk(&["--once", "--screen", "needs-you"], &config));
    assert!(
        out.contains("Fixture failing job") && out.contains("fixture dependency failed"),
        "{out}"
    );
    assert!(!out.contains("Recovered job"), "{out}");
    fs::write(cron.join("jobs.json"), "{invalid").unwrap();
    let unavailable = stdout(&hsk(&["--once", "--screen", "needs-you"], &config));
    assert!(
        unavailable.contains("coverage is incomplete"),
        "{unavailable}"
    );
}

#[test]
fn mixed_run_hides_private_task_scope_before_reporting_ordinary_public_review() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let runs = root.join("runs");
    let run = runs.join("mixed");
    let cfg = config(root, &["runs"], &runs);
    let now = hsk_types::now_rfc3339();
    let mut lines = Vec::new();
    for (id, scope) in [
        ("public-repair", serde_json::json!({"board":"operations"})),
        (
            "private-task-marker",
            serde_json::json!({"board":"example-person-private"}),
        ),
    ] {
        lines.push(serde_json::json!({"type":"task_finished","run_id":"mixed","task_id":id,"ts":now,"status":"done","wall_ms":1,"attempt":1,"accepted":false}).to_string());
        let dir = run.join("tasks").join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("spec.json"),
            serde_json::json!({"id":id,"workdir":"/fixture/public","metadata":scope}).to_string(),
        )
        .unwrap();
    }
    fs::write(run.join("run.jsonl"), lines.join("\n") + "\n").unwrap();
    let txt = stdout(&hsk(&["--once", "--screen", "needs-you"], &cfg));
    assert!(txt.contains("public-repair"), "public task missing");
    assert!(
        !txt.contains("private-task-marker"),
        "private task visible on mixed run"
    );
}
