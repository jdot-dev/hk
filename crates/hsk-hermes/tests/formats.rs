use std::{
    fs,
    io::{self, BufReader, Cursor, Read},
    path::Path,
    time::Instant,
};

use hsk_hermes::{
    kanban::{self, CardStatus},
    profile::{self, ModelConfig, ProfileError},
    stream::{self, StreamRecord},
    time::{self, TimeError},
};

const STREAM: &str = include_str!("fixtures/stream.stdout");
const PROFILE: &str = include_str!("fixtures/profile.yaml");

fn write_config(directory: &Path, contents: &str) {
    fs::create_dir_all(directory).unwrap();
    fs::write(directory.join("config.yaml"), contents).unwrap();
}

#[test]
fn discovery_skips_shadowed_default() {
    let root = tempfile::tempdir().unwrap();
    write_config(root.path(), "model: home\n");
    let shadow = root.path().join("profiles/default");
    write_config(&shadow, "model: leftover\n");
    for has_config in [true, false] {
        if !has_config {
            fs::remove_file(shadow.join("config.yaml")).unwrap();
        }
        let found = profile::discover(root.path());
        assert_eq!(found.profiles.len(), 1);
        assert_eq!(found.profiles[0].name, "default");
        assert_eq!(found.profiles[0].path, root.path().canonicalize().unwrap());
        assert_eq!(found.skipped.len(), 1);
        assert_eq!(found.skipped[0].name, "default");
        assert_eq!(found.skipped[0].path, shadow.canonicalize().unwrap());
        assert_eq!(
            found.skipped[0].reason.as_deref(),
            Some("shadowed by the home's own default profile")
        );
        assert!(found.errors.is_empty());
    }
}

#[test]
fn discovery_ignores_dot_directories() {
    let root = tempfile::tempdir().unwrap();
    write_config(root.path(), "model: home\n");
    fs::create_dir_all(root.path().join("profiles/.deleted")).unwrap();
    write_config(&root.path().join("profiles/.locks"), "model: hidden\n");
    let found = profile::discover(root.path());
    assert!(found.skipped.is_empty());
    assert_eq!(found.profiles.len(), 1);
    assert_eq!(found.profiles[0].name, "default");
    assert!(found.errors.is_empty());
}

#[test]
fn discovery_profile_names_are_unique() {
    let root = tempfile::tempdir().unwrap();
    write_config(root.path(), "model: home\n");
    for name in ["default", "alpha", "beta"] {
        write_config(&root.path().join("profiles").join(name), "model: named\n");
    }
    let found = profile::discover(root.path());
    let names: std::collections::BTreeSet<_> = found
        .profiles
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names.len(), found.profiles.len());
    assert_eq!(names, ["alpha", "beta", "default"].into_iter().collect());
}

#[test]
fn every_record_type_and_unknown_payload() {
    let records: Vec<_> = STREAM.lines().filter_map(stream::parse_line).collect();
    assert_eq!(records.len(), 7);
    let StreamRecord::System(system) = &records[0] else {
        panic!("system")
    };
    assert_eq!(system.timestamp, Some(1730000000000));
    assert_eq!(system.subtype.as_deref(), Some("init"));
    let StreamRecord::Text(text) = &records[1] else {
        panic!("text")
    };
    assert_eq!(text.text.as_deref(), Some("partial response"));
    let StreamRecord::ToolUse(tool) = &records[2] else {
        panic!("tool use")
    };
    assert_eq!(tool.name.as_deref(), Some("read_file"));
    assert_eq!(tool.tool_call_id.as_deref(), Some("call-1"));
    assert_eq!(
        tool.input.as_ref().unwrap()["options"],
        serde_json::json!([1, true, null])
    );
    let StreamRecord::ToolResult(tool) = &records[3] else {
        panic!("tool result")
    };
    assert_eq!(tool.output.as_deref(), Some("synthetic contents"));
    assert_eq!(tool.duration_ms, Some(0.5));
    assert_eq!(tool.is_error, Some(false));
    let StreamRecord::Other {
        record_type,
        fields,
    } = &records[4]
    else {
        panic!("other")
    };
    assert_eq!(record_type, "future_event");
    assert_eq!(fields["payload"]["preserved"], true);
    assert!(matches!(&records[5], StreamRecord::Result(_)));
    assert!(matches!(&records[6], StreamRecord::Result(_)));
}

#[test]
fn last_result_wins_and_noise_is_counted() {
    let outcome = stream::collect(Cursor::new(STREAM));
    assert_eq!(outcome.session_id.as_deref(), Some("session-final"));
    assert_eq!(outcome.model.as_deref(), Some("synthetic-router"));
    assert_eq!(outcome.final_text.as_deref(), Some("final response"));
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.error, None);
    assert_eq!(
        (outcome.tool_calls, outcome.records, outcome.noise_lines),
        (1, 7, 3)
    );
    assert_eq!(
        outcome.tokens,
        Some(stream::Tokens {
            input: Some(10),
            output: Some(20),
            total: Some(30),
            cache_read: Some(4),
            cache_write: Some(5)
        })
    );
}

#[test]
fn no_result_is_not_a_success_or_final_text() {
    let outcome = stream::collect(Cursor::new(include_str!(
        "fixtures/stream-no-result.stdout"
    )));
    assert_eq!(outcome.session_id.as_deref(), Some("unfinished"));
    assert_eq!(outcome.model.as_deref(), Some("synthetic-router"));
    assert_eq!(outcome.final_text, None);
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.tokens, None);
    assert_eq!(outcome.error, None);
    assert_eq!(
        (outcome.tool_calls, outcome.records, outcome.noise_lines),
        (1, 3, 2)
    );
    assert_eq!(
        stream::collect(Cursor::new("")),
        stream::StreamOutcome::default()
    );
}

#[test]
fn result_error_is_preserved() {
    let outcome = stream::collect(Cursor::new(include_str!("fixtures/stream-error.jsonl")));
    assert_eq!(outcome.exit_code, Some(78));
    assert_eq!(
        outcome.error.as_deref(),
        Some("synthetic provider configuration failure")
    );
}

#[test]
fn sparse_last_result_clears_previous_result_fields() {
    let input = format!("{STREAM}\n{{\"type\":\"result\"}}\n");
    let outcome = stream::collect(Cursor::new(input));
    assert_eq!(outcome.session_id.as_deref(), Some("session-init"));
    assert_eq!(outcome.final_text, None);
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.tokens, None);
    assert_eq!(outcome.error, None);
}

#[test]
fn noise_and_missing_fields_are_tolerated() {
    for line in ["", "noise", "[]", "null", "42", "{}", r#"{"type":42}"#] {
        assert!(stream::parse_line(line).is_none(), "{line}");
    }
    for kind in ["system", "text", "tool_use", "tool_result", "result", "new"] {
        let input = format!(r#"{{"type":"{kind}"}}"#);
        assert!(stream::parse_line(&input).is_some());
        assert!(serde_json::from_str::<StreamRecord>(&input).is_ok());
    }
}

struct FailedRead;
impl Read for FailedRead {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("synthetic read failure"))
    }
}

#[test]
fn stream_io_failure_is_visible_after_a_result() {
    let reader = Cursor::new(include_str!("fixtures/stream-error.jsonl")).chain(FailedRead);
    let outcome = stream::collect(BufReader::new(reader));
    let error = outcome.error.unwrap();
    assert!(error.contains("synthetic provider configuration failure"));
    assert!(error.contains("stdout read failed"));
    assert_eq!(outcome.records, 1);
}

#[test]
fn discovery_and_per_file_errors_are_independent() {
    let root = tempfile::tempdir().unwrap();
    write_config(root.path(), PROFILE);
    write_config(
        &root.path().join("profiles/zeta"),
        include_str!("fixtures/profile-legacy.yaml"),
    );
    write_config(&root.path().join("profiles/alpha"), PROFILE);
    write_config(
        &root.path().join("profiles/broken"),
        include_str!("fixtures/profile-invalid.yaml"),
    );
    fs::create_dir_all(root.path().join("profiles/no-config")).unwrap();
    fs::write(root.path().join("profiles/ordinary-file"), "ignored").unwrap();
    let found = profile::discover(root.path());
    assert!(found.errors.is_empty());
    assert_eq!(
        found
            .profiles
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "broken", "default", "zeta"]
    );
    assert_eq!(found.skipped.len(), 1);
    assert_eq!(found.skipped[0].name, "no-config");
    assert_eq!(found.profiles[2].path, root.path());
    let loaded: Vec<_> = found
        .profiles
        .iter()
        .map(|entry| profile::load(&entry.path.join("config.yaml")))
        .collect();
    assert_eq!(loaded.iter().filter(|config| config.is_ok()).count(), 3);
    assert!(
        matches!(&loaded[1], Err(ProfileError::InvalidYaml { path }) if path == &root.path().join("profiles/broken/config.yaml"))
    );
    assert!(!format!("{:?}", loaded[1]).contains("SYNTHETIC_INVALID_CREDENTIAL"));
    assert!(matches!(
        profile::load(&root.path().join("absent.yaml")),
        Err(ProfileError::Io { .. })
    ));
}

#[test]
fn typed_profile_drops_all_synthetic_credentials() {
    let root = tempfile::tempdir().unwrap();
    write_config(root.path(), PROFILE);
    let config = profile::load(&root.path().join("config.yaml")).unwrap();
    let debug = format!("{config:#?}");
    assert!(!debug.contains("SYNTHETIC_"), "credential marker in Debug");
    assert!(!debug.contains("api_key"));
    let Some(ModelConfig::Settings(model)) = config.model else {
        panic!("mapping model")
    };
    assert_eq!(model.default.as_deref(), Some("synthetic-primary"));
    assert_eq!(model.context_length, Some(65536));
    assert!(profile::providers_equal(
        model.provider.as_deref().unwrap(),
        "custom:omniroute"
    ));
    assert!(!profile::providers_equal("custom:one", "custom:two"));
    assert_eq!(
        config.fallback_providers.unwrap()[0].context_length,
        Some(32768)
    );
    assert_eq!(config.toolsets.unwrap(), ["files", "search"]);
    assert_eq!(config.agent.unwrap().max_turns, Some(12));
    let compression = config.compression.unwrap();
    assert_eq!(compression.threshold, Some(0.8));
    assert_eq!(compression.threshold_tokens, None);
    assert_eq!(config.memory.unwrap().memory_enabled, Some(false));
    let delegation = config.delegation.unwrap();
    assert_eq!(delegation.max_concurrent_children, Some(10));
    assert_eq!(delegation.child_timeout_seconds, None);
    assert_eq!(
        delegation.routes.unwrap()["quick"].model.as_deref(),
        Some("synthetic-fast")
    );
    assert_eq!(config.kanban.unwrap().failure_limit, Some(3));
    assert_eq!(config.max_live_sessions, Some(4));
}

#[test]
fn legacy_and_empty_configs_and_secret_safe_errors() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.yaml");
    write_config(root.path(), include_str!("fixtures/profile-legacy.yaml"));
    assert_eq!(
        profile::load(&path).unwrap().model,
        Some(ModelConfig::Name("synthetic-legacy-alias".into()))
    );
    write_config(root.path(), "{}");
    assert_eq!(
        profile::load(&path).unwrap(),
        profile::ProfileConfig::default()
    );
    write_config(
        root.path(),
        "agent: { max_turns: SYNTHETIC_INVALID_VALUE }\napi_key: SYNTHETIC_SECRET",
    );
    let error = profile::load(&path).unwrap_err();
    assert!(matches!(error, ProfileError::InvalidYaml { .. }));
    assert!(!format!("{error:?} {error}").contains("SYNTHETIC_"));
}

#[test]
fn missing_named_profiles_and_filesystem_errors_are_visible() {
    let root = tempfile::tempdir().unwrap();
    let found = profile::discover(root.path());
    assert_eq!(found.profiles.len(), 1);
    assert_eq!(found.profiles[0].name, "default");
    assert!(found.errors.is_empty());
    fs::write(root.path().join("profiles"), "not a directory").unwrap();
    let found = profile::discover(root.path());
    assert_eq!(found.profiles.len(), 1);
    assert_eq!(found.errors.len(), 1);
}

#[test]
fn nullable_kanban_fields_and_leading_noise() {
    let cards = kanban::parse_list(include_str!("fixtures/kanban.stdout")).unwrap();
    assert_eq!(cards.len(), 2);
    let card = &cards[0];
    assert_eq!(card.id.as_deref(), Some("card-synthetic"));
    assert_eq!(card.status, Some(CardStatus::Ready));
    assert_eq!(card.priority, Some(2.0));
    assert_eq!(card.created_at, Some(1730000000));
    assert_eq!(card.skills.as_deref(), Some([].as_slice()));
    assert!(card.tenant.is_none() && card.branch_name.is_none() && card.project_id.is_none());
    assert!(card.started_at.is_none() && card.completed_at.is_none() && card.result.is_none());
    assert!(card.max_runtime_seconds.is_none() && card.max_retries.is_none());
    assert!(
        card.model_override.is_none()
            && card.provider_override.is_none()
            && card.session_id.is_none()
    );
    assert!(card.workflow_template_id.is_none() && card.current_step_key.is_none());
    assert!(card.completion_contract.is_none() && card.last_failure_error.is_none());
    assert_eq!(
        cards[1].status,
        Some(CardStatus::Other("future_status".into()))
    );
}

#[test]
fn all_statuses_and_list_errors() {
    for (raw, expected) in [
        ("triage", CardStatus::Triage),
        ("backlog", CardStatus::Backlog),
        ("todo", CardStatus::Todo),
        ("scheduled", CardStatus::Scheduled),
        ("ready", CardStatus::Ready),
        ("running", CardStatus::Running),
        ("review", CardStatus::Review),
        ("blocked", CardStatus::Blocked),
        ("done", CardStatus::Done),
        ("archived", CardStatus::Archived),
    ] {
        assert_eq!(
            serde_json::from_value::<CardStatus>(serde_json::json!(raw)).unwrap(),
            expected
        );
    }
    assert_eq!(
        CardStatus::from("worker_lost".to_owned()),
        CardStatus::Other("worker_lost".into())
    );
    assert!(kanban::parse_list("warning\n[]").unwrap().is_empty());
    assert_eq!(
        kanban::parse_list("[{}]").unwrap(),
        [kanban::KanbanCard::default()]
    );
    assert!(matches!(
        kanban::parse_list("noise only"),
        Err(kanban::ParseListError::MissingArray)
    ));
    assert!(matches!(
        kanban::parse_list("noise\n[{broken]"),
        Err(kanban::ParseListError::Json(_))
    ));
}

#[test]
fn four_timestamp_encodings_and_errors() {
    assert_eq!(time::real_seconds_to_millis(1.2349), Ok(1234));
    assert_eq!(time::real_seconds_to_millis(-1.2349), Ok(-1234));
    assert_eq!(time::seconds_to_millis(1730000000), Ok(1730000000000));
    assert_eq!(time::seconds_to_millis(-1), Ok(-1000));
    assert_eq!(time::millis_to_millis(1730000000123), 1730000000123);
    assert_eq!(time::iso_to_millis("1970-01-01T00:00:01.234Z"), Ok(1234));
    assert_eq!(
        time::iso_to_millis("1970-01-01T01:00:01.234+01:00"),
        Ok(1234)
    );
    assert_eq!(time::iso_to_millis("1969-12-31T23:59:59Z"), Ok(-1000));
    assert_eq!(time::iso_to_millis("1970-01-01T00:00:01.234"), Ok(1234));
    assert_eq!(time::iso_to_millis("1969-12-31T23:59:59.999999Z"), Ok(-1));
    assert_eq!(time::iso_to_millis("1970-01-01T00:00:00.999999"), Ok(999));
    for invalid in [
        "invalid",
        "1970-01-01",
        "2025-02-29T01:00:00Z",
        "1970-01-01T00:00:00+99:00",
    ] {
        assert_eq!(time::iso_to_millis(invalid), Err(TimeError::InvalidIso));
    }
    assert_eq!(
        time::seconds_to_millis(i64::MAX),
        Err(TimeError::OutOfRange)
    );
    assert_eq!(
        time::seconds_to_millis(i64::MIN),
        Err(TimeError::OutOfRange)
    );
    for nonfinite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(
            time::real_seconds_to_millis(nonfinite),
            Err(TimeError::NonFinite)
        );
    }
    assert_eq!(
        time::real_seconds_to_millis(f64::MAX),
        Err(TimeError::OutOfRange)
    );
    assert_eq!(
        time::real_seconds_to_millis(i64::MAX as f64 / 1000.0),
        Err(TimeError::OutOfRange)
    );
}

#[test]
#[ignore = "run explicitly with --release --ignored --nocapture for the profile benchmark"]
fn benchmark_discover_and_load_200_profiles() {
    let root = tempfile::tempdir().unwrap();
    // Exactly 200 profiles: one default and 199 named profiles, each 60 KiB.
    let mut config = format!("{PROFILE}\nsynthetic_padding: \"");
    config.push_str(&"x".repeat(60 * 1024 - config.len() - 2));
    config.push_str("\"\n");
    assert_eq!(config.len(), 60 * 1024);
    write_config(root.path(), &config);
    for index in 0..199 {
        write_config(
            &root.path().join(format!("profiles/profile-{index:03}")),
            &config,
        );
    }
    let start = Instant::now();
    let discovered = profile::discover(root.path());
    let loaded: Vec<_> = discovered
        .profiles
        .iter()
        .map(|entry| profile::load(&entry.path.join("config.yaml")).unwrap())
        .collect();
    let elapsed = start.elapsed();
    assert_eq!(loaded.len(), 200);
    assert!(discovered.skipped.is_empty() && discovered.errors.is_empty());
    println!(
        "discover + load: {} profiles, {} bytes/config, {:.3} ms (release={})",
        loaded.len(),
        config.len(),
        elapsed.as_secs_f64() * 1000.0,
        !cfg!(debug_assertions)
    );
}

#[test]
fn invalid_utf8_and_oversized_lines_are_noise() {
    let mut bytes = b"\xff\n".to_vec();
    bytes.extend_from_slice(b"{\"type\":\"result\",\"text\":\"");
    bytes.extend(std::iter::repeat_n(b'x', 8 * 1024 * 1024));
    bytes.extend_from_slice(b"\"}\n{\"type\":\"result\",\"text\":\"kept\"}\n");
    let out = stream::collect(Cursor::new(bytes));
    assert_eq!(out.final_text.as_deref(), Some("kept"));
    assert_eq!((out.records, out.noise_lines), (1, 2));
}

#[test]
fn lenient_records_and_cards() {
    let StreamRecord::Result(r) = stream::parse_line(r#"{"type":"result","timestamp":12.5,"exit_code":0.0,"text":"ok","session_id":[],"tokens":{"input":3.9,"output":"bad","total":4.0},"error":{"kind":"oops"}}"#).unwrap() else { panic!() };
    assert_eq!(r.timestamp, Some(12));
    assert_eq!(r.exit_code, Some(0));
    assert_eq!(r.session_id, None);
    assert_eq!(r.error.as_deref(), Some(r#"{"kind":"oops"}"#));
    let t = r.tokens.unwrap();
    assert_eq!((t.input, t.output, t.total), (Some(3), None, Some(4)));
    let cards = kanban::parse_list("noise\n[{\"id\":\"good\",\"title\":{},\"created_at\":3.5,\"max_retries\":2.0}]\ntrailing noise").unwrap();
    assert_eq!(cards[0].id.as_deref(), Some("good"));
    assert_eq!(cards[0].title, None);
    assert_eq!(cards[0].created_at, Some(3));
    assert_eq!(cards[0].max_retries, Some(2));
}

#[test]
fn symlink_profiles_and_duplicate_keys() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    write_config(&target, "model: first\nmodel: last\n");
    fs::create_dir(root.path().join("profiles")).unwrap();
    symlink(&target, root.path().join("profiles/linked")).unwrap();
    symlink(
        root.path().join("missing"),
        root.path().join("profiles/broken-link"),
    )
    .unwrap();
    let found = profile::discover(root.path());
    assert!(
        found
            .profiles
            .iter()
            .any(|p| p.name == "linked" && p.path == target)
    );
    assert!(found.skipped.iter().any(|p| p.name == "broken-link"));
    match profile::load(&target.join("config.yaml")) {
        Ok(c) => assert_eq!(c.model, Some(ModelConfig::Name("last".into()))),
        Err(e) => assert!(e.to_string().contains("duplicate key")),
    }
    let other = root.path().join("profiles/config-link");
    fs::create_dir(&other).unwrap();
    symlink(target.join("config.yaml"), other.join("config.yaml")).unwrap();
    assert!(
        profile::discover(root.path())
            .profiles
            .iter()
            .any(|p| p.name == "config-link")
    );
}
