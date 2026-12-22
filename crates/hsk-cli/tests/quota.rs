//! `hsk quota` and the brief's quota line against synthetic rollouts.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
/// Write a config whose Codex sessions root holds one fresh rollout at `used` percent.
fn fixture(root: &Path, used: Option<f64>, guard: &str) -> PathBuf {
    let sessions = root.join("sessions");
    let config = root.join("config.toml");
    fs::write(
        &config,
        format!(
            "enabled_sources = ['codex']\n{guard}\n[sources]\nprivate_prefixes = ['example-person']\ncodex_sessions = '{}'\nruns_root = '{}'\n",
            sessions.display(),
            root.join("runs").display()
        ),
    )
    .unwrap();
    if let Some(used) = used {
        // An old start-day directory with a file written just now, as on a live machine.
        let day = sessions.join(chrono_free_day(now_secs() - 3 * 86_400));
        fs::create_dir_all(&day).unwrap();
        fs::write(
            day.join("rollout-synthetic.jsonl"),
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"s\",\"cwd\":\"/synthetic/work\",\"model_provider\":\"synthetic\",\"base_instructions\":{{\"text\":\"SYNTHETIC_PRIVATE_BODY\"}}}}}}\n{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"content\":\"SYNTHETIC_PRIVATE_BODY\"}}}}\n{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":{used},\"window_minutes\":10080,\"resets_at\":{}}},\"secondary\":null,\"plan_type\":\"pro\"}}}}}}\n",
                // 1970-01-01 was a Thursday; pick the next Tuesday 17:45 UTC after now.
                next_tuesday_1745(now_secs())
            ),
        )
        .unwrap();
    }
    config
}
/// `YYYY/MM/DD` in UTC without a date library (civil-from-days).
fn chrono_free_day(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}/{month:02}/{day:02}")
}
fn next_tuesday_1745(now: u64) -> u64 {
    let day = now / 86_400;
    // Day 0 was a Thursday, so Tuesday is day 5 modulo 7.
    let mut tuesday = day - (day + 2) % 7 + 7;
    if tuesday * 86_400 + 17 * 3600 + 45 * 60 > now + 7 * 86_400 {
        tuesday -= 7;
    }
    tuesday * 86_400 + 17 * 3600 + 45 * 60
}
fn quota(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hsk"))
        .env_clear()
        .env("HOME", config.parent().unwrap())
        .env("TZ", "UTC")
        .arg("quota")
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .unwrap()
}
fn text(output: &Output) -> String {
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn quota_prints_the_reading_and_exits_by_threshold() {
    for (used, plain, check) in [(42.0, 0, 0), (72.0, 0, 1), (93.0, 2, 2)] {
        let tmp = tempfile::tempdir().unwrap();
        let config = fixture(tmp.path(), Some(used), "");
        let output = quota(&config, &[]);
        let printed = text(&output);
        assert_eq!(output.status.code(), Some(plain), "{printed}");
        assert!(printed.starts_with(&format!("used       {used}%\nwindow     weekly (10080 min)\nresets     Tue 17:45\nsource age ")), "{printed}");
        assert!(printed.contains("\nplan       pro\n"), "{printed}");
        assert!(!printed.contains("SYNTHETIC_PRIVATE_BODY"));

        let output = quota(&config, &["--check"]);
        let printed = text(&output);
        assert_eq!(output.status.code(), Some(check), "{printed}");
        assert_eq!(printed.lines().count(), 1);
        assert!(
            printed.contains(&format!("Codex weekly quota {used}%, resets Tue 17:45")),
            "{printed}"
        );

        let output = quota(&config, &["--json"]);
        let value: serde_json::Value = serde_json::from_str(&text(&output)).unwrap();
        assert_eq!(output.status.code(), Some(plain));
        assert_eq!(value["used_percent"], used);
        assert_eq!(value["window_minutes"], 10_080);
        assert_eq!(value["plan_type"], "pro");
        assert_eq!(value["resets_local"], "Tue 17:45");
        assert!(value["source_age_secs"].as_u64().unwrap() < 600);
        for key in [
            "resets_at",
            "level",
            "warn_percent",
            "stop_percent",
            "stale",
        ] {
            assert!(!value[key].is_null(), "{key}");
        }
    }
}

#[test]
fn quota_uses_the_configured_guard_section() {
    let tmp = tempfile::tempdir().unwrap();
    let config = fixture(
        tmp.path(),
        Some(42.0),
        "[codex_guard]\nwarn_percent = 30\nstop_percent = 40",
    );
    assert_eq!(quota(&config, &[]).status.code(), Some(2));
    let output = quota(&config, &["--check"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output).starts_with("stop: "));
}

#[test]
fn quota_without_rate_limit_data_says_so_and_exits_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let config = fixture(tmp.path(), None, "");
    let output = quota(&config, &["--check"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output),
        "unknown: no Codex rate-limit data (no rollout files started in the last 30 days)\n"
    );
    let output = quota(&config, &[]);
    assert_eq!(output.status.code(), Some(0));
    assert!(text(&output).starts_with("used       unknown ("));
    assert!(
        !tmp.path().join(".config").exists(),
        "quota must not create a config"
    );
}

#[test]
fn brief_includes_the_quota_line() {
    let tmp = tempfile::tempdir().unwrap();
    let config = fixture(tmp.path(), Some(42.0), "");
    let output = Command::new(env!("CARGO_BIN_EXE_hk"))
        .env_clear()
        .env("HOME", tmp.path())
        .env("TZ", "UTC")
        .arg("brief")
        .arg("--config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8(output.stdout).unwrap();
    assert!(
        printed.contains("\n## Codex quota\n\ncx 42% · resets Tue 17:45\n"),
        "{printed}"
    );
    assert!(!printed.contains("SYNTHETIC_PRIVATE_BODY"));
}
