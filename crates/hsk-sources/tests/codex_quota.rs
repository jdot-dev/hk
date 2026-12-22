//! Synthetic Codex rollout fixtures: layouts, record shapes and quota selection.
use hsk_sources::quota::FixedOffset;
use hsk_sources::{
    FleetItem, SourcesConfig,
    codex::CodexReader,
    quota::{self, CodexGuard, GuardLevel, QuotaSample, QuotaStatus, Tone},
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::TempDir;

/// 2023-11-14T22:13:20Z, a Tuesday.
const NOW: u64 = 1_700_000_000_000;
/// Tuesday 22:45 UTC, which is Tuesday 17:45 at UTC-5.
const RESET: i64 = 1_700_001_900;
const HOUR: u64 = 3_600_000;
const DAY: u64 = 24 * HOUR;
const SECRET: &str = "SYNTHETIC_PRIVATE_BODY";

fn config(root: &Path) -> SourcesConfig {
    SourcesConfig {
        codex_sessions: root.join("sessions"),
        ..SourcesConfig::for_home(root)
    }
}
fn rollout(config: &SourcesConfig, dir: &str, name: &str, content: &str, age: u64) -> PathBuf {
    let path = config.codex_sessions.join(dir).join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    fs::File::open(&path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(NOW - age))
        .unwrap();
    path
}
/// The first record as written before November 2026: three fields.
fn meta(id: &str) -> String {
    format!(
        "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/synthetic/{id}\",\"model_provider\":\"synthetic\"}}}}\n"
    )
}
/// The first record as written now: envelope fields plus many payload keys, some holding text.
fn meta_current(id: &str) -> String {
    format!(
        "{{\"timestamp\":\"2023-11-14T20:00:00.000Z\",\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{{\"account_scoped\":true,\"base_instructions\":{{\"text\":\"{SECRET}\"}},\"cli_version\":\"0.0.0\",\"context_window\":{{\"size\":1}},\"creator_account_id\":\"a\",\"creator_user_id\":\"u\",\"cwd\":\"/synthetic/{id}\",\"git\":{{\"branch\":\"{SECRET}\"}},\"history_mode\":\"x\",\"id\":\"{id}\",\"model_provider\":\"synthetic\",\"multi_agent_version\":\"1\",\"originator\":\"x\",\"parent_thread_id\":\"p\",\"runtime_workspace_roots\":[\"/synthetic\"],\"session_id\":\"s\",\"source\":\"cli\",\"subagent_history_start_ordinal\":3,\"thread_source\":\"x\",\"timestamp\":\"2023-11-14T20:00:00.000Z\"}}}}\n"
    )
}
/// A token-count record in the current shape, with the weekly window in `primary`.
fn count(time: &str, used: f64, plan: &str) -> String {
    format!(
        "{{\"timestamp\":\"{time}\",\"ordinal\":7,\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":1,\"note\":\"{SECRET}\"}},\"rate_limits\":{{\"limit_id\":\"x\",\"limit_name\":null,\"primary\":{{\"used_percent\":{used},\"window_minutes\":10080,\"resets_at\":{RESET}}},\"secondary\":null,\"credits\":{{\"has_credits\":false,\"unlimited\":false,\"balance\":\"0\"}},\"individual_limit\":null,\"spend_control_reached\":null,\"plan_type\":{plan},\"rate_limit_reached_type\":null}}}}}}\n"
    )
}
/// Records that carry session content and must never be kept.
fn noise() -> String {
    format!(
        "{{\"timestamp\":\"2023-11-14T20:00:01.000Z\",\"ordinal\":1,\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"{SECRET}\"}}]}}}}\n{{\"timestamp\":\"2023-11-14T20:00:02.000Z\",\"ordinal\":2,\"type\":\"token_usage_record\",\"payload\":{{\"thread_id\":\"t\",\"usage\":{{\"input_tokens\":1}}}}}}\n{{\"timestamp\":\"2023-11-14T20:00:03.000Z\",\"ordinal\":3,\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"item\":{{\"text\":\"{SECRET}\"}}}}}}\n{{\"timestamp\":\"2023-11-14T20:00:04.000Z\",\"ordinal\":4,\"type\":\"response_item\",\"payload\":{{\"type\":\"custom_tool_call_output\",\"output\":\"{SECRET}\"}}}}\n"
    )
}
fn keys(reader: &CodexReader) -> Vec<&str> {
    reader.items().iter().map(|i| i.key.as_str()).collect()
}
fn sample(reader: &CodexReader) -> QuotaSample {
    reader.quota().sample.clone().expect("a quota sample")
}

/// The shape found on the live machine: a session keeps appending to the rollout in the
/// directory of the day it started, so the newest files sit in day directories older than the
/// two-day window even though they were modified an hour ago.
#[test]
fn long_lived_session_in_an_old_start_day_directory_is_listed_with_its_quota() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    rollout(
        &cfg,
        "2023/11/11",
        "rollout-2023-11-11T09-00-00-long.jsonl",
        &format!(
            "{}{}",
            meta("long"),
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":37}}}}\n"
        ),
        HOUR,
    );
    let mut reader = CodexReader::default();
    let snapshot = reader.refresh(&cfg, NOW);
    assert_eq!(snapshot.error, None);
    assert_eq!(keys(&reader), ["codex:long"]);
    assert_eq!(reader.weekly_used_percent(), Some(37.0));
}

#[test]
fn layouts_today_directory_flat_root_archives_and_lookback() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    // Started today: the only layout the reader handled before.
    rollout(&cfg, "2023/11/14", "rollout-today.jsonl", &meta("today"), 0);
    // Directly under the sessions root.
    rollout(&cfg, "", "rollout-flat.jsonl", &meta("flat"), HOUR);
    // Compressed archives, other files and non-date directories are not rollouts.
    rollout(&cfg, "2023/11/14", "rollout-packed.jsonl.zst", "zstd", 0);
    rollout(&cfg, "2023/11/14", "notes.jsonl", &meta("notes"), 0);
    rollout(&cfg, "tmp/11/14", "rollout-odd.jsonl", &meta("odd"), 0);
    // Started before the lookback horizon: not searched, however recently it was touched.
    rollout(
        &cfg,
        "2023/09/30",
        "rollout-ancient.jsonl",
        &meta("ancient"),
        0,
    );
    rollout(
        &cfg,
        "2022/12/31",
        "rollout-lastyear.jsonl",
        &meta("lastyear"),
        0,
    );
    // Inside the lookback but not modified within the listing window: no row.
    rollout(
        &cfg,
        "2023/11/01",
        "rollout-quiet.jsonl",
        &meta("quiet"),
        5 * DAY,
    );
    let mut reader = CodexReader::default();
    let snapshot = reader.refresh(&cfg, NOW);
    assert_eq!(snapshot.error, None);
    assert_eq!(snapshot.skipped, 0);
    assert_eq!(keys(&reader), ["codex:today", "codex:flat"]);
}

#[test]
fn current_record_shape_yields_window_reset_plan_and_record_time() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    rollout(
        &cfg,
        "2023/11/13",
        "rollout-current.jsonl",
        &format!(
            "{}{}{}{}",
            meta_current("current"),
            count("2023-11-14T21:00:00.000Z", 12.0, "\"pro\""),
            noise(),
            count("2023-11-14T22:00:00.000Z", 42.5, "\"pro\""),
        ),
        10_000,
    );
    let mut reader = CodexReader::default();
    let snapshot = reader.refresh(&cfg, NOW);
    assert_eq!((snapshot.error, snapshot.skipped), (None, 0));
    assert_eq!(keys(&reader), ["codex:current"]);
    assert_eq!(
        sample(&reader),
        QuotaSample {
            used_percent: 42.5,
            window_minutes: Some(10_080),
            resets_at: Some(RESET),
            plan_type: Some("pro".into()),
            recorded_ms: NOW - 800_000,
            source_modified_ms: NOW - 10_000,
        }
    );
    assert_eq!(reader.quota().reason, "");
}

#[test]
fn old_record_shape_without_window_reset_plan_or_timestamp_still_gives_a_percentage() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    rollout(
        &cfg,
        "2023/11/14",
        "rollout-old.jsonl",
        &format!(
            "{}{}",
            meta("old"),
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":45},\"plan_type\":null}}}\n"
        ),
        2000,
    );
    let mut reader = CodexReader::default();
    reader.refresh(&cfg, NOW);
    assert_eq!(
        sample(&reader),
        QuotaSample {
            used_percent: 45.0,
            window_minutes: None,
            resets_at: None,
            plan_type: None,
            recorded_ms: NOW - 2000,
            source_modified_ms: NOW - 2000,
        }
    );
}

/// Not seen on the live machine; kept so a short window in `primary` is never shown as weekly.
#[test]
fn two_window_shape_uses_the_longest_window_and_resolves_relative_resets() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    rollout(
        &cfg,
        "2023/11/14",
        "rollout-two.jsonl",
        &format!(
            "{}{}",
            meta("two"),
            "{\"timestamp\":\"2023-11-14T22:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":91,\"window_minutes\":300,\"resets_in_seconds\":60},\"secondary\":{\"used_percent\":18,\"window_minutes\":10080,\"resets_in_seconds\":3600}}}}\n"
        ),
        0,
    );
    let mut reader = CodexReader::default();
    reader.refresh(&cfg, NOW);
    let found = sample(&reader);
    assert_eq!(found.used_percent, 18.0);
    assert_eq!(found.window_minutes, Some(10_080));
    assert_eq!(found.resets_at, Some((NOW as i64 - 800_000) / 1000 + 3600));
}

#[test]
fn quota_is_the_newest_record_across_the_newest_files_not_the_newest_file() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    // Newest file: no rate-limit data at all.
    rollout(&cfg, "2023/11/14", "rollout-a.jsonl", &meta("a"), 0);
    // Second newest file: rate limits present but the window is null (seen live).
    rollout(
        &cfg,
        "2023/11/14",
        "rollout-b.jsonl",
        &format!(
            "{}{}",
            meta_current("b"),
            "{\"timestamp\":\"2023-11-14T22:10:00.000Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":null,\"secondary\":null,\"plan_type\":null}}}\n"
        ),
        1000,
    );
    // Third newest file, but its last record is older than the fourth file's.
    rollout(
        &cfg,
        "2023/11/13",
        "rollout-c.jsonl",
        &format!(
            "{}{}",
            meta_current("c"),
            count("2023-11-14T19:00:00.000Z", 30.0, "\"pro\"")
        ),
        2000,
    );
    rollout(
        &cfg,
        "2023/11/12",
        "rollout-d.jsonl",
        &format!(
            "{}{}{}",
            meta_current("d"),
            count("2023-11-14T18:00:00.000Z", 20.0, "\"pro\""),
            count("2023-11-14T21:30:00.000Z", 64.0, "null")
        ),
        3000,
    );
    // Modified too long ago to be listed, yet still among the newest files read for quota.
    rollout(
        &cfg,
        "2023/11/08",
        "rollout-e.jsonl",
        &format!(
            "{}{}",
            meta_current("e"),
            count("2023-11-09T10:00:00.000Z", 99.0, "\"pro\"")
        ),
        5 * DAY,
    );
    let mut reader = CodexReader::default();
    let snapshot = reader.refresh(&cfg, NOW);
    assert_eq!((snapshot.error, snapshot.skipped), (None, 0));
    assert_eq!(keys(&reader), ["codex:a", "codex:b", "codex:c", "codex:d"]);
    let found = sample(&reader);
    assert_eq!(found.used_percent, 64.0);
    assert_eq!(found.plan_type, None);
    assert_eq!(found.source_modified_ms, NOW - 3000);
    // A second refresh reads nothing new and keeps the same answer.
    reader.refresh(&cfg, NOW);
    assert_eq!(sample(&reader).used_percent, 64.0);
    // Only the newest `codex_limit` files are read.
    let narrow = SourcesConfig {
        codex_limit: 3,
        ..cfg
    };
    let mut reader = CodexReader::default();
    reader.refresh(&narrow, NOW);
    assert_eq!(sample(&reader).used_percent, 30.0);
}

#[test]
fn no_rate_limit_data_gives_no_sample_and_a_reason() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let mut reader = CodexReader::default();
    reader.refresh(&cfg, NOW);
    assert_eq!(reader.quota().sample, None);
    assert_eq!(
        reader.quota().reason,
        "no rollout files started in the last 30 days"
    );
    rollout(&cfg, "2023/11/14", "rollout-a.jsonl", &meta("a"), 0);
    rollout(
        &cfg,
        "2023/11/14",
        "rollout-b.jsonl",
        &format!(
            "{}{}",
            meta("b"),
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":\"high\"}}}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":\"none\"}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\"}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":250}}}}\n"
        ),
        0,
    );
    let snapshot = reader.refresh(&cfg, NOW);
    assert_eq!((snapshot.error, snapshot.skipped), (None, 0));
    assert_eq!(reader.quota().sample, None);
    assert_eq!(reader.weekly_used_percent(), None);
    assert_eq!(
        reader.quota().reason,
        "2 newest rollouts read (0 private), none has rate-limit data"
    );
    let status = reader.quota();
    assert_eq!(status.gauge(NOW, FixedOffset::UTC), "cx ?");
    assert_eq!(
        status.level(CodexGuard::default(), NOW),
        GuardLevel::Unknown
    );
    assert_eq!(
        status.explain(NOW),
        "quota unknown: 2 newest rollouts read (0 private), none has rate-limit data"
    );
}

#[test]
fn nothing_from_session_content_is_stored_or_deserialized() {
    // The row type has a fixed set of fields, none of which is a body, prompt or output.
    let row: FleetItem = serde_json::from_value(serde_json::json!({
        "key": "codex:x", "source": "codex", "title": "t", "state": "idle", "detail": "d",
        "updated_ms": 1, "attention": "a", "open_hint": "o", "parent": "p",
    }))
    .unwrap();
    let FleetItem {
        model_evidence: _,
        key: _,
        source: _,
        title: _,
        state: _,
        detail: _,
        updated_ms: _,
        attention: _,
        open_hint: _,
        parent: _,
        origin: _,
    } = row.clone();
    let mut fields: Vec<String> = serde_json::to_value(&row)
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "attention",
            "detail",
            "key",
            "open_hint",
            "parent",
            "source",
            "state",
            "title",
            "updated_ms"
        ]
    );
    // The same holds for the quota sample: numbers and a plan label only.
    let QuotaSample {
        used_percent: _,
        window_minutes: _,
        resets_at: _,
        plan_type: _,
        recorded_ms: _,
        source_modified_ms: _,
    } = QuotaSample {
        used_percent: 0.0,
        window_minutes: None,
        resets_at: None,
        plan_type: None,
        recorded_ms: 0,
        source_modified_ms: 0,
    };

    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    // A timestamp that is not a short string is dropped, not kept; unknown keys are ignored.
    let odd = format!(
        "{{\"timestamp\":{{\"text\":\"{SECRET}\"}},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":43,\"note\":\"{SECRET}\"}},\"note\":\"{SECRET}\",\"plan_type\":\"{SECRET} {SECRET}\"}}}}}}\n"
    );
    rollout(
        &cfg,
        "2023/11/14",
        "rollout-body.jsonl",
        &format!(
            "{}{}{}{}",
            meta_current("body"),
            noise(),
            count(
                "2023-11-14T22:00:00.000Z",
                42.0,
                &format!("\"{SECRET}{SECRET}\"")
            ),
            odd,
        ),
        0,
    );
    let mut reader = CodexReader::default();
    let snapshot = reader.refresh(&cfg, NOW);
    assert_eq!((snapshot.error.clone(), snapshot.skipped), (None, 0));
    assert_eq!(reader.weekly_used_percent(), Some(43.0));
    let item = &reader.items()[0];
    assert_eq!(item.title, "body");
    assert_eq!(item.detail, "body synthetic");
    assert_eq!(item.attention, None);
    assert_eq!(item.open_hint, None);
    // The reader's whole state, which includes every decoded record it kept.
    let state = format!("{reader:?} {snapshot:?}");
    assert!(!state.contains(SECRET), "{state}");
    // A plan label is a short identifier or nothing, so it cannot carry a body.
    let mut reader = CodexReader::default();
    let only_plan = SourcesConfig {
        codex_sessions: tmp.path().join("plan"),
        ..cfg
    };
    rollout(
        &only_plan,
        "2023/11/14",
        "rollout-plan.jsonl",
        &format!(
            "{}{}",
            meta("plan"),
            count(
                "2023-11-14T22:00:00.000Z",
                42.0,
                &format!("\"{}\"", "p".repeat(500))
            )
        ),
        0,
    );
    reader.refresh(&only_plan, NOW);
    assert_eq!(sample(&reader).used_percent, 42.0);
    assert_eq!(sample(&reader).plan_type, None);
}

fn status(used: f64, resets_at: Option<i64>) -> QuotaStatus {
    QuotaStatus {
        sample: Some(QuotaSample {
            used_percent: used,
            window_minutes: Some(10_080),
            resets_at,
            plan_type: None,
            recorded_ms: NOW - 60_000,
            source_modified_ms: NOW - 30_000,
        }),
        reason: String::new(),
    }
}

#[test]
fn reset_time_uses_the_injected_clock_and_time_zone() {
    let new_york = FixedOffset::from_hours(-5).unwrap();
    let utc = FixedOffset::UTC;
    let tokyo = FixedOffset::from_hours(9).unwrap();
    assert_eq!(quota::reset_label(RESET, new_york).unwrap(), "Tue 17:45");
    assert_eq!(quota::reset_label(RESET, utc).unwrap(), "Tue 22:45");
    assert_eq!(quota::reset_label(RESET, tokyo).unwrap(), "Wed 07:45");
    assert_eq!(quota::reset_label(i64::MAX, utc), None);
    let s = status(42.9, Some(RESET));
    assert_eq!(s.gauge(NOW, new_york), "cx 42% · resets Tue 17:45");
    assert_eq!(s.gauge(NOW, tokyo), "cx 42% · resets Wed 07:45");
    assert_eq!(s.gauge_short(), "cx 42%");
    assert_eq!(status(42.0, None).gauge(NOW, utc), "cx 42%");
    // One second before the reset the sample is current; at the reset it is stale.
    let before = RESET as u64 * 1000 - 1000;
    let at = RESET as u64 * 1000;
    assert_eq!(s.gauge(before, new_york), "cx 42% · resets Tue 17:45");
    assert_eq!(s.gauge(at, new_york), "cx 42% · stale, reset Tue 17:45");
    assert!(s.current(before).is_some());
    assert!(s.current(at).is_none());
    assert_eq!(status(95.0, Some(RESET)).tone(at), Tone::Normal);
    assert_eq!(
        status(95.0, Some(RESET)).level(CodexGuard::default(), at),
        GuardLevel::Unknown
    );
    assert_eq!(
        status(95.0, Some(RESET)).strip(CodexGuard::default(), at, utc),
        None
    );
    assert_eq!(
        s.explain(at),
        "quota 42% from a record 1960s old (its window has since reset)"
    );
    assert_eq!(s.explain(NOW), "quota 42% from a record 60s old");
}

#[test]
fn colour_thresholds_are_60_and_85() {
    for (used, tone) in [
        (0.0, Tone::Normal),
        (59.9, Tone::Normal),
        (60.0, Tone::NeedsYou),
        (84.9, Tone::NeedsYou),
        (85.0, Tone::Failed),
        (100.0, Tone::Failed),
    ] {
        assert_eq!(status(used, Some(RESET)).tone(NOW), tone, "{used}");
    }
    assert_eq!(QuotaStatus::default().tone(NOW), Tone::Normal);
}

#[test]
fn guard_levels_strip_text_and_exit_codes() {
    let guard = CodexGuard::default();
    assert_eq!((guard.warn_percent, guard.stop_percent), (70, 90));
    let zone = FixedOffset::from_hours(-5).unwrap();
    for (used, level, code) in [
        (69.9, GuardLevel::Clear, 0),
        (70.0, GuardLevel::Warn, 1),
        (89.9, GuardLevel::Warn, 1),
        (90.0, GuardLevel::Stop, 2),
    ] {
        let s = status(used, Some(RESET));
        assert_eq!(s.level(guard, NOW), level, "{used}");
        assert_eq!(level.exit_code(), code);
        assert_eq!(s.strip(guard, NOW, zone).is_some(), code > 0, "{used}");
    }
    assert_eq!(GuardLevel::Unknown.exit_code(), 0);
    assert_eq!(
        status(72.4, Some(RESET)).strip(guard, NOW, zone),
        Some((
            GuardLevel::Warn,
            "Codex weekly quota 72%, resets Tue 17:45".into()
        ))
    );
    assert_eq!(
        status(93.0, None).strip(guard, NOW, zone),
        Some((GuardLevel::Stop, "Codex weekly quota 93%".into()))
    );
    assert_eq!(quota::window_label(Some(300)), "5h window");
    assert_eq!(quota::window_label(Some(4320)), "3d window");
    assert_eq!(quota::window_label(None), "window");

    let custom =
        CodexGuard::from_tui_config("theme = 'neon'\n[codex_guard]\nwarn_percent = 50\n").unwrap();
    assert_eq!((custom.warn_percent, custom.stop_percent), (50, 90));
    assert_eq!(status(55.0, None).level(custom, NOW), GuardLevel::Warn);
    assert_eq!(CodexGuard::from_tui_config("").unwrap(), guard);
    assert!(CodexGuard::from_tui_config("[codex_guard]\nwarn_percent = 'x'\n").is_err());
}
