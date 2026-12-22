use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

fn config(root: &Path) -> PathBuf {
    let p = root.join("brief.toml");
    fs::write(&p,format!("enabled_sources = [\"runs\"]\nexclude_profiles = [\"other-private\"]\n[sources]\nruns_root = {:?}\n",root.join("runs").to_str().unwrap())).unwrap();
    p
}
fn event(kind: &str, r: &str, id: &str, t: &str, seq: u64) -> Value {
    json!({"type":kind,"run_id":r,"task_id":id,"ts":t,"seq":seq})
}
fn finished(r: &str, id: &str, t: &str, seq: u64, status: &str, attempt: u32) -> Value {
    let mut v = event("task_finished", r, id, t, seq);
    v["status"] = json!(status);
    v["attempt"] = json!(attempt);
    v
}
fn ledger(root: &Path, dir: &str, events: &[Value]) -> PathBuf {
    let p = root.join("runs").join(dir);
    fs::create_dir_all(&p).unwrap();
    fs::write(
        p.join("run.jsonl"),
        events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    p
}
fn run(bin: &str, config: &Path, output: Option<&Path>) -> std::process::Output {
    let mut c = Command::new(bin);
    c.env("HOME", config.parent().unwrap())
        .arg("brief")
        .arg("--config")
        .arg(config);
    if let Some(path) = output {
        c.arg("--output").arg(path);
    }
    c.output().unwrap()
}
#[test]
fn both_names_report_latest_visible_in_window_evidence_and_only_recorded_cost() {
    let tmp = tempfile::Builder::new()
        .prefix("HK (safe) ")
        .tempdir()
        .unwrap();
    let root = tmp.path();
    let cfg = config(root);
    // Synthetic owner prefix; no personal identifier is a compiled default.
    let base = fs::read_to_string(&cfg).unwrap();
    fs::write(&cfg, format!("{base}private_prefixes = [\"00-x-000\"]\n")).unwrap();
    let now = hsk_types::now_rfc3339();
    let old = "2001-01-01T00:00:00Z";
    let future = "2126-01-01T00:00:00Z";
    let mut pass = finished("r1", "same", &now, 5, "done", 2);
    pass["accepted"] = json!(true);
    pass["cost_usd"] = json!(-1.0);
    let mut inconclusive = finished("r1", "review", &now, 8, "done", 1);
    inconclusive["accepted"] = Value::Null;
    let mut blocked = event("task_blocked", "r1", "pending", &now, 7);
    blocked["until_ms"] = json!(9_000_000_000_000i64);
    let mut expired = event("task_blocked", "r1", "expired", &now, 9);
    expired["until_ms"] = json!(0);
    let mut hidden = finished("r1", "secret-board-sentinel", &now, 15, "done", 1);
    hidden["metadata"] = json!({"board":"00-x-000-private"});
    let mut stale_attempt = finished("r1", "stale-receipt", &now, 17, "done", 2);
    stale_attempt["accepted"] = json!(false);
    let r1 = ledger(
        root,
        "one",
        &[
            pass,
            finished("r1", "same", &now, 2, "failed", 1),
            finished("r1", "old", old, 3, "done", 1),
            finished("r1", "future", future, 10, "done", 1),
            blocked,
            expired,
            inconclusive,
            hidden,
            stale_attempt,
            finished("r1", "private-spec-sentinel", &now, 12, "done", 1),
            finished("r1", "retrying", &now, 13, "failed", 1),
            event("task_started", "r1", "retrying", &now, 14),
            finished(
                "r1",
                "x](https://invalid)/\n##injected",
                &now,
                18,
                "done",
                1,
            ),
        ],
    );
    let tasks = r1.join("tasks");
    for id in ["same", "review", "stale-receipt", "private-spec-sentinel"] {
        fs::create_dir_all(tasks.join(id)).unwrap();
    }
    fs::write(tasks.join("same/receipt.json"),json!({"run_id":"r1","task_id":"same","attempt":2,"status":"done","actual_cost_usd":0.125,"usage":{"total_tokens":90000}}).to_string()).unwrap();
    fs::write(
        tasks.join("review/receipt.json"),
        json!({"run_id":"r1","task_id":"review","attempt":1,"status":"done","ended_at":now})
            .to_string(),
    )
    .unwrap();
    fs::write(
        tasks.join("review/result.json"),
        json!({"task_id":"review","ended_at":now,"acceptance_note":"private reason text"})
            .to_string(),
    )
    .unwrap();
    fs::write(tasks.join("stale-receipt/receipt.json"),json!({"run_id":"r1","task_id":"stale-receipt","attempt":1,"status":"done","cost_usd":90000}).to_string()).unwrap();
    fs::write(
        tasks.join("private-spec-sentinel/spec.json"),
        json!({"metadata":{"profile":"other-private"}}).to_string(),
    )
    .unwrap();
    ledger(root, "two", &[finished("r2", "same", &now, 1, "failed", 1)]);
    let out = run(env!("CARGO_BIN_EXE_hk"), &cfg, None);
    assert!(out.status.success(), "{:?}", out.stderr);
    let s = String::from_utf8(out.stdout).unwrap();
    for expected in [
        "completed: 3",
        "failed: 1",
        "blocked: 1",
        "USD 0.125000",
        "Unknown for 4",
        "accepted",
        "inconclusive",
        "rejected",
        "`r2`",
        "`pending`",
    ] {
        assert!(s.contains(expected), "{expected}\n{s}");
    }
    for forbidden in [
        "90000",
        "##injected",
        "https://invalid",
        "private reason text",
        "`old`",
        "`future`",
        "`expired`",
        "`retrying`",
        "sentinel",
    ] {
        assert!(!s.contains(forbidden), "{forbidden}");
    }
    let mut links = 0;
    for line in s.lines().filter(|l| l.contains("[ledger line ")) {
        let (_, tail) = line.split_once("[ledger line ").unwrap();
        let (number, target) = tail.split_once("](").unwrap();
        let target = target.strip_suffix(") |").unwrap();
        assert!(target.contains("%20%28safe%29%20"));
        let dest = PathBuf::from(
            target
                .replace("%20", " ")
                .replace("%28", "(")
                .replace("%29", ")"),
        );
        assert!(dest.starts_with(root.join("runs")));
        let raw = fs::read_to_string(dest).unwrap();
        let ev: Value = serde_json::from_str(
            raw.lines()
                .nth(number.parse::<usize>().unwrap() - 1)
                .unwrap(),
        )
        .unwrap();
        assert!(line.contains(&format!("`{}`", ev["task_id"].as_str().unwrap())));
        links += 1;
    }
    assert_eq!(links, 1, "only the fully public ledger can be linked");
    assert!(
        s.lines()
            .filter(|l| l.starts_with("| `r1` "))
            .all(|l| !l.contains("[ledger line"))
    );
    let outfile = root.join("brief.md");
    let legacy = run(env!("CARGO_BIN_EXE_hsk"), &cfg, Some(&outfile));
    assert!(legacy.status.success());
    assert!(legacy.stdout.is_empty());
    assert!(
        fs::read_to_string(outfile)
            .unwrap()
            .contains("completed: 3")
    );
}
#[test]
fn partial_evidence_reports_unknown_ignores_symlinks_and_protects_output() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let cfg = config(root);
    let now = hsk_types::now_rfc3339();
    let private = root.join("external.json");
    fs::write(
        &private,
        finished("outside", "hidden-sentinel", &now, 1, "done", 1).to_string(),
    )
    .unwrap();
    let dir = root.join("runs/symlink");
    fs::create_dir_all(&dir).unwrap();
    symlink(&private, dir.join("run.jsonl")).unwrap();
    let ok = ledger(
        root,
        "regular",
        &[finished("public", "ok", &now, 1, "done", 1)],
    );
    fs::create_dir_all(ok.join("tasks/ok")).unwrap();
    fs::write(root.join("outside-spec"), "{}").unwrap();
    symlink(root.join("outside-spec"), ok.join("tasks/ok/spec.json")).unwrap();
    let broken = ledger(root, "partial", &[]);
    fs::write(broken.join("run.jsonl"), "{\"type\":").unwrap();
    let out = run(env!("CARGO_BIN_EXE_hk"), &cfg, None);
    assert!(out.status.success());
    let md = String::from_utf8(out.stdout).unwrap();
    assert!(md.contains("Coverage: incomplete"));
    assert!(md.contains("cost: unknown"));
    assert!(md.contains("completed: 0"));
    assert!(!md.contains("sentinel"));
    let link = root.join("out.md");
    symlink(&private, &link).unwrap();
    assert!(
        !run(env!("CARGO_BIN_EXE_hk"), &cfg, Some(&link))
            .status
            .success()
    );
    assert!(!fs::read_to_string(private).unwrap().starts_with("# HK"));
}

#[test]
fn reversed_legacy_attempts_at_one_timestamp_do_not_inherit_old_receipt() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let cfg = config(root);
    let ts = hsk_types::now_rfc3339();
    let mut winner = finished("run", "task", &ts, 0, "done", 2);
    winner["accepted"] = json!(true);
    let loser = finished("run", "task", &ts, 0, "failed", 1);
    for (events, winner_line) in [
        (vec![loser.clone(), winner.clone()], 2),
        (vec![winner, loser], 1),
    ] {
        let path = ledger(root, "attempts", &events);
        let dir = path.join("tasks/task");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("receipt.json"),json!({"run_id":"run","task_id":"task","attempt":1,"status":"failed","actual_cost_usd":0.40}).to_string()).unwrap();
        let out = run(env!("CARGO_BIN_EXE_hk"), &cfg, None);
        assert!(out.status.success());
        let txt = String::from_utf8(out.stdout).unwrap();
        assert!(txt.contains("completed: 1"));
        assert!(txt.contains("| 2 | accepted |"));
        assert!(txt.contains("cost: unknown"));
        assert!(!txt.contains("0.40"));
        assert!(txt.contains(&format!("[ledger line {winner_line}]")));
    }
}

#[test]
fn configured_visibility_and_reconciled_cost_apply_before_export() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let cfg = config(root);
    let orig = fs::read_to_string(&cfg).unwrap();
    fs::write(
        &cfg,
        format!(
            "{orig}\nprivate_prefixes = [\"restricted\"]\nprivate_prefixes_replace_defaults = true\n"
        ),
    )
    .unwrap();
    let now = hsk_types::now_rfc3339();
    let mut public = finished("mixed", "legal-notice", &now, 1, "done", 1);
    public["cost_usd"] = json!(0.10);
    let mut first = finished("mixed", "trusted", &now, 2, "done", 1);
    first["cost_usd"] = json!(-1);
    let dir = ledger(
        root,
        "mixed",
        &[
            public,
            first,
            finished("mixed", "redacted-marker", &now, 3, "failed", 1),
        ],
    );
    for (id, usd) in [("legal-notice", 0.42), ("trusted", 0.25)] {
        let t = dir.join("tasks").join(id);
        fs::create_dir_all(&t).unwrap();
        fs::write(t.join("receipt.json"),json!({"task_id":id,"run_id":"mixed","attempt":1,"status":"done","actual_cost_usd":usd}).to_string()).unwrap();
    }
    let private = dir.join("tasks/redacted-marker");
    fs::create_dir(&private).unwrap();
    fs::write(
        private.join("spec.json"),
        json!({"metadata":{"profile_name":"restricted-tenant"}}).to_string(),
    )
    .unwrap();
    let output = run(env!("CARGO_BIN_EXE_hk"), &cfg, None);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("`legal-notice`"));
    assert!(text.contains("completed: 2"));
    assert!(text.contains("failed: 0"));
    assert!(text.contains("USD 0.670000"));
    assert!(!text.contains("redacted-marker"));
    assert!(!text.contains("[ledger line"));
}
