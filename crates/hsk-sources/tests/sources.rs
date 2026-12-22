use hsk_sources::{
    codex::CodexReader,
    kanban::KanbanReader,
    omh_dag::OmhDagReader,
    retrieval::RetrievalReader,
    routes::{self, Cost, FilterMode, Route, RoutesReader},
    runs::{self, EventTail, FakeLiveness, RunsReader},
    skills::SkillsReader,
    tmux::TmuxReader,
    *,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::TempDir;

fn output(s: impl AsRef<[u8]>) -> Result<CommandOutput, SourceError> {
    Ok(CommandOutput {
        status: 0,
        stdout: s.as_ref().to_vec(),
        stderr: vec![],
    })
}
fn write(path: &Path, text: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
fn config(root: &Path) -> SourcesConfig {
    SourcesConfig {
        runs_root: root.join("runs"),
        hermes_home: root.join("hermes"),
        codex_sessions: root.join("sessions"),
        skill_dirs: vec![root.join("skills")],
        router_key_env: "HSK_SYNTHETIC_MISSING_KEY".into(),
        ..Default::default()
    }
}
const NOW: u64 = 1_700_000_000_000;
fn set_modified(path: &Path, ms: u64) {
    fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
        .unwrap();
}
fn rollout(config: &SourcesConfig, day: &str, name: &str, content: &str, age: u64) -> PathBuf {
    let p = config
        .codex_sessions
        .join(day)
        .join(format!("rollout-{name}.jsonl"));
    write(&p, content);
    set_modified(&p, NOW - age);
    p
}

#[test]
fn tmux_happy_noise_bad_middle_empty_and_failure_cache() {
    let config = SourcesConfig::default();
    let runner = FakeCommandRunner::new([
        output(
            "startup warning\ns:0.1|work|rustc|100|1699999999\nmalformed\ns:0.2|old|bash|200|1\n",
        ),
        Ok(CommandOutput {
            status: 7,
            stderr: b"do not expose this".to_vec(),
            ..Default::default()
        }),
        Err(SourceError::Timeout),
        output(""),
    ]);
    let mut reader = TmuxReader::default();
    let s = reader.refresh(&runner, &config, NOW);
    assert_eq!(s.items.len(), 2);
    assert_eq!(s.skipped, 2);
    assert_eq!(s.items[0].state, ItemState::Running);
    assert_eq!(s.items[1].state, ItemState::Idle);
    assert!(
        s.items[0]
            .open_hint
            .as_ref()
            .unwrap()
            .contains("switch-client")
    );
    for now in [NOW + 1, NOW + 2] {
        let stale = reader.refresh(&runner, &config, now);
        assert_eq!(stale.items, s.items);
        assert!(stale.error.is_some());
        assert!(!stale.error.unwrap().contains("do not expose"));
    }
    assert!(reader.refresh(&runner, &config, NOW + 3).items.is_empty());
    assert_eq!(runner.calls()[0].args[0], "list-panes");
}

#[test]
fn tmux_unknown_activity_and_shell_quoted_target() {
    let runner = FakeCommandRunner::new([output(
        "s'$(evil):0.1|title\nnew|cmd|42|bad\ns'$(evil):0.1|title|cmd|42|bad\n",
    )]);
    let s = TmuxReader::default().refresh(&runner, &SourcesConfig::default(), NOW);
    assert_eq!(s.items.len(), 1);
    assert_eq!(s.items[0].state, ItemState::Unknown);
    assert!(s.items[0].open_hint.as_ref().unwrap().contains("'\\''"));
}

#[test]
fn kanban_happy_malformed_noise_empty_failures_and_excluded_never_queried() {
    let config = SourcesConfig {
        boards: vec!["default".into(), "legal".into(), "default".into()],
        ..Default::default()
    };
    let runner = FakeCommandRunner::new([
        output(
            "[plugin warning]\nnoise\n[{\"id\":\"1\",\"title\":\"one\",\"status\":\"running\",\"created_at\":2},null,{\"id\":\"2\",\"status\":\"blocked\"},{\"id\":\"3\",\"status\":\"review\"}]\ntrailing",
        ),
        Ok(CommandOutput {
            status: 1,
            ..Default::default()
        }),
        Err(SourceError::Timeout),
        output("[]"),
    ]);
    let mut reader = KanbanReader::default();
    let first = reader.refresh(&runner, &config, NOW);
    assert_eq!(first.items.len(), 3);
    assert_eq!(first.skipped, 1);
    assert_eq!(first.items[0].updated_ms, 2000);
    assert_eq!(first.items[1].state, ItemState::Blocked);
    assert!(first.items[1].attention.is_some());
    assert_eq!(first.items[2].state, ItemState::NeedsYou);
    for _ in 0..2 {
        let s = reader.refresh(&runner, &config, NOW);
        assert_eq!(s.items, first.items);
        assert!(s.error.is_some());
    }
    assert!(reader.refresh(&runner, &config, NOW).items.is_empty());
    assert_eq!(runner.calls().len(), 4);
    assert!(
        runner
            .calls()
            .iter()
            .all(|c| !c.args.iter().any(|a| a == "legal"))
    );
}

#[test]
fn kanban_status_mapping_and_per_board_stale_cache() {
    let statuses = [
        "triage",
        "backlog",
        "todo",
        "scheduled",
        "ready",
        "done",
        "archived",
        "future",
    ];
    let cards: Vec<_> = statuses
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"id":i.to_string(),"status":s}))
        .collect();
    let runner = FakeCommandRunner::new([
        output(serde_json::to_vec(&cards).unwrap()),
        output("[]"),
        Err(SourceError::Timeout),
        output(r#"[{"id":"fresh","status":"running"}]"#),
    ]);
    let config = SourcesConfig {
        boards: vec!["a".into(), "b".into()],
        ..Default::default()
    };
    let mut reader = KanbanReader::default();
    let s = reader.refresh(&runner, &config, NOW);
    assert!(s.items[..5].iter().all(|i| i.state == ItemState::Waiting));
    assert!(s.items[5..7].iter().all(|i| i.state == ItemState::Done));
    assert_eq!(s.items[7].state, ItemState::Unknown);
    let s = reader.refresh(&runner, &config, NOW);
    assert_eq!(s.items.len(), 9);
    assert!(s.error.is_some());
}

#[test]
fn runs_partial_ledger_completion_replacement_truncation_and_dead_supervisor() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let dir = cfg.runs_root.join("r1");
    let ledger = dir.join("run.jsonl");
    write(
        &ledger,
        concat!(
            "{\"type\":\"run_started\",\"run_id\":\"r\",\"seq\":1}\n",
            "noise\n",
            "{\"type\":\"task_queued\",\"task_id\":\"t\"}\n",
            "{\"type\":\"task_started\",\"task_id\":\"t\"}"
        ),
    );
    write(&dir.join("supervisor.pid"), r#"{"pid":42,"start_time":99}"#);
    let live = FakeLiveness {
        alive: [(42, 99)].into(),
    };
    let dead = FakeLiveness::default();
    let mut reader = RunsReader::new(&cfg.runs_root);
    let s = reader.refresh(&live, NOW);
    assert_eq!(s.skipped, 1);
    assert_eq!(s.items.len(), 2);
    assert_eq!(s.items[1].state, ItemState::Waiting);
    let s = reader.refresh(&live, NOW + 1);
    assert_eq!(s.skipped, 0);
    assert_eq!(s.items[1].state, ItemState::Waiting);
    fs::OpenOptions::new()
        .append(true)
        .open(&ledger)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    assert_eq!(
        reader.refresh(&live, NOW).items[1].state,
        ItemState::Running
    );
    let s = reader.refresh(&dead, NOW);
    assert_eq!(s.items[0].state, ItemState::Failed);
    assert_eq!(s.items[0].attention.as_deref(), Some("supervisor died"));
    assert_eq!(
        reader.evidence(&s.items[1].key).unwrap().worker_log,
        dir.join("tasks/t/worker.log")
    );
    let replacement = dir.join("replacement");
    write(&replacement, "{\"type\":\"run_finished\",\"failed\":0}\n");
    fs::rename(replacement, &ledger).unwrap();
    let s = reader.refresh(&dead, NOW);
    assert_eq!(s.items.len(), 1);
    assert_eq!(s.items[0].state, ItemState::Done);
    assert_eq!(s.items[0].attention, None);
    write(&ledger, b"{}");
    let s = reader.refresh(&dead, NOW);
    assert_eq!(s.items.len(), 1);
    assert_eq!(s.items[0].state, ItemState::Failed);
}

#[test]
fn runs_empty_unknown_records_bad_middle_and_root_failure() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let mut reader = RunsReader::new(&cfg.runs_root);
    let dead = FakeLiveness::default();
    assert!(reader.refresh(&dead, NOW).items.is_empty());
    let ledger = cfg.runs_root.join("r/run.jsonl");
    write(
        &ledger,
        concat!(
            "{\"type\":\"run_started\"}\n",
            "{bad}\n",
            "{\"type\":\"task_blocked\",\"task_id\":\"a\"}\n",
            "{\"type\":\"future\",\"seq\":999}\n",
            "{\"type\":\"task_finished\",\"task_id\":\"b\",\"status\":\"future\"}\n"
        ),
    );
    let first = reader.refresh(&dead, NOW);
    assert_eq!(first.skipped, 2);
    assert_eq!(first.items[1].state, ItemState::Blocked);
    assert_eq!(first.items[2].state, ItemState::Unknown);
    let old = tmp.path().join("old");
    fs::rename(&cfg.runs_root, &old).unwrap();
    write(&cfg.runs_root, "not a directory");
    let s = reader.refresh(&dead, NOW);
    assert!(s.error.is_some());
    assert_eq!(s.items, first.items);
    assert!(runs::evidence_paths(tmp.path(), "../escape").is_none());
}

#[test]
fn events_incremental_partial_future_variant_bad_utf8_and_replacement() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("events.jsonl");
    write(
        &path,
        b"{\"type\":\"future\",\"seq\":1}\n\xff\n{\"type\":\"finished\"",
    );
    let mut tail = EventTail::default();
    let first = tail.refresh(&path, 5, NOW);
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.skipped, 1);
    let offset = tail.offset(&path);
    assert_eq!(tail.refresh(&path, 5, NOW).items, first.items);
    assert_eq!(tail.offset(&path), offset);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"}\n")
        .unwrap();
    assert_eq!(tail.refresh(&path, 5, NOW).items.len(), 2);
    let p = tmp.path().join("replacement");
    write(&p, b"{\"type\":\"new\"}\n");
    fs::rename(p, &path).unwrap();
    assert_eq!(tail.refresh(&path, 5, NOW).items[0]["type"], "new");
    fs::remove_file(&path).unwrap();
    let s = tail.refresh(&path, 5, NOW);
    assert!(s.error.is_some());
    assert_eq!(s.items.len(), 1);
    write(&path, b"");
    assert!(tail.refresh(&path, 5, NOW).items.is_empty());
}

#[test]
fn process_start_identity_parser_handles_spaces_parentheses_and_pid_reuse() {
    let fields = format!("1 (weird ) process) S {} 12345", vec!["0"; 18].join(" "));
    assert_eq!(runs::parse_proc_stat(&fields), Some(('S', 12345)));
    assert_eq!(runs::supervisor_identity("42 999"), Some((42, 999)));
    assert_eq!(
        runs::supervisor_identity(r#"{"pid":42,"start_time_ticks":999}"#),
        Some((42, 999))
    );
    use runs::ProcessLiveness;
    let f = FakeLiveness {
        alive: [(42, 999)].into(),
    };
    assert!(f.is_alive(42, 999));
    assert!(!f.is_alive(42, 998));
}

#[test]
fn codex_happy_first_line_required_malformed_middle_last_quota_and_days_limit() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let mut reader = CodexReader::default();
    assert!(reader.refresh(&cfg, NOW).items.is_empty());
    rollout(
        &cfg,
        "2023/11/14",
        "good",
        concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"one\",\"cwd\":\"/synthetic\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":10}}}}\n",
            "broken\n",
            "{\"type\":\"response_item\",\"payload\":{\"message\":\"SYNTHETIC_PRIVATE_BODY\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":45}}}}\n"
        ),
        1000,
    );
    rollout(
        &cfg,
        "2023/11/13",
        "old",
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"old\"}}\n",
        200_000,
    );
    rollout(
        &cfg,
        "2023/11/14",
        "bad",
        "noise\n{\"type\":\"session_meta\",\"payload\":{\"id\":\"bad\"}}\n",
        0,
    );
    rollout(
        &cfg,
        "2023/11/12",
        "outside",
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"outside\"}}\n",
        // Outside the listing window by modification time, not by directory name.
        5 * 86_400_000,
    );
    let s = reader.refresh(&cfg, NOW);
    assert_eq!(s.items.len(), 2);
    assert_eq!(s.skipped, 2);
    assert_eq!(s.items[0].state, ItemState::Running);
    assert_eq!(s.items[1].state, ItemState::Idle);
    assert_eq!(reader.weekly_used_percent(), Some(45.0));
    assert!(!format!("{reader:?}").contains("SYNTHETIC_PRIVATE_BODY"));
    let cfg = SourcesConfig {
        codex_limit: 1,
        ..cfg
    };
    assert!(reader.refresh(&cfg, NOW).items.is_empty());
}

#[test]
fn codex_preserves_stale_rows_on_unreadable_file_and_source_failure() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let mut reader = CodexReader::default();
    let path = rollout(
        &cfg,
        "2023/11/14",
        "one",
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"one\"}}\n",
        0,
    );
    let first = reader.refresh(&cfg, NOW);
    write(&path, "not metadata\n");
    set_modified(&path, NOW);
    assert_eq!(reader.refresh(&cfg, NOW).items, first.items);
    fs::remove_file(&path).unwrap();
    fs::remove_dir(path.parent().unwrap()).unwrap();
    write(path.parent().unwrap(), "bad day directory");
    let s = reader.refresh(&cfg, NOW);
    assert!(s.error.is_some());
    assert_eq!(s.items, first.items);
}

#[test]
fn omh_happy_malformed_middle_empty_and_corrupt_file_cache() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let mut reader = OmhDagReader::default();
    assert!(reader.refresh(&cfg, NOW).items.is_empty());
    let path = cfg
        .hermes_home
        .join("profiles/dev/omh/runtime/dag/run/state.json");
    write(&path,json!({"name":"Example","goal":"Build","updated_at":"2023-11-14T22:13:20Z","nodes":[{"id":"a","label":"first","attempts":[{"outcome":"completed"}]},null,{"id":"b","depends_on":["a"],"attempts":[{"outcome":null}]},{"id":"c","depends_on":["b"]}]}).to_string());
    let first = reader.refresh(&cfg, NOW);
    assert_eq!(first.items.len(), 4);
    assert_eq!(first.skipped, 1);
    assert_eq!(first.items[0].state, ItemState::Running);
    assert_eq!(first.items[3].state, ItemState::Waiting);
    assert_eq!(first.items[0].updated_ms, NOW);
    write(&path, "noise\nmalformed");
    let s = reader.refresh(&cfg, NOW);
    assert_eq!(s.skipped, 1);
    assert_eq!(s.items, first.items);
    fs::remove_file(&path).unwrap();
    assert!(reader.refresh(&cfg, NOW).items.is_empty());
}

#[test]
fn omh_cancelled_mapping_nodes_and_unknown_outcomes() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let path = cfg.hermes_home.join("profiles/a/omh/runtime/dag/b/c.json");
    write(&path,json!({"cancelled_at":"now","nodes":{"one":{"attempts":[{"outcome":"done"}]},"two":{"attempts":[{"outcome":"future"}]}}}).to_string());
    let s = OmhDagReader::default().refresh(&cfg, NOW);
    assert_eq!(s.items[0].state, ItemState::Cancelled);
    assert_eq!(s.items[1].state, ItemState::Done);
    assert_eq!(s.items[2].state, ItemState::Cancelled);
}

#[test]
fn route_cost_every_rule() {
    let cases = [
        ("llamacpp/free", json!({"input":3}), Cost::Paid),
        ("llama-cpp/m", Value::Null, Cost::Local),
        ("local-alias", Value::Null, Cost::Unknown),
        ("cloud/m:free", json!({"input":3}), Cost::Paid),
        ("cloud/FREE-model", Value::Null, Cost::Unknown),
        ("cloud/zero", json!({"input":"0","output":0}), Cost::Free),
        ("cloud/paid", json!({"input":0,"output":"1.2"}), Cost::Paid),
        ("alias", Value::Null, Cost::Unknown),
        ("empty", json!({}), Cost::Unknown),
        ("bad", json!({"input":"unknown"}), Cost::Unknown),
        ("negative", json!({"input":-1}), Cost::Unknown),
        (
            "mixed",
            json!({"input":0,"output":"unknown"}),
            Cost::Unknown,
        ),
    ];
    for (id, pricing, want) in cases {
        assert_eq!(routes::classify_cost(id, &pricing), want, "{id}");
    }
}

#[test]
fn routes_happy_bad_middle_empty_http_failure_timeout_filter_and_pins() {
    let cfg = SourcesConfig::default();
    let fake=FakeHttpGet::new([Ok(br#"{"data":[{"id":"x/model","context_length":100,"pricing":{"input":1}},null,{"id":"alias"},{"id":"x/model"}]}"#.to_vec()),Ok(br#"{"data":[]}"#.to_vec()),Err(SourceError::HttpStatus(503)),Err(SourceError::Timeout),Ok(b"noise".to_vec()),Ok(br#"{"data":[]}"#.to_vec()),Ok(br#"{"data":[]}"#.to_vec())]);
    let mut reader = RoutesReader::default();
    let first = reader.refresh(&fake, &cfg, NOW);
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.skipped, 2);
    assert_eq!(first.items[1].group, "alias");
    assert_eq!(
        routes::filter(&first.items, "x/", FilterMode::Prefix).len(),
        1
    );
    assert_eq!(
        routes::filter(&first.items, "odel", FilterMode::Substring).len(),
        1
    );
    assert_eq!(
        routes::pinned(
            &first.items,
            &["alias".into(), "absent".into(), "alias".into()]
        )
        .len(),
        1
    );
    for _ in 0..3 {
        let s = reader.refresh(&fake, &cfg, NOW);
        assert_eq!(s.items, first.items);
        assert!(s.error.is_some());
    }
    assert!(reader.refresh(&fake, &cfg, NOW).items.is_empty());
    assert_eq!(fake.calls()[0].url, "http://127.0.0.1:20128/v1/models");
}

#[test]
#[ignore = "release-mode latency acceptance"]
fn routes_5000_filter_under_50ms() {
    assert!(
        !std::hint::black_box(cfg!(debug_assertions)),
        "run this benchmark with --release"
    );
    let routes: Vec<_> = (0..5000)
        .map(|i| Route {
            output_modalities: None,
            base_url: "http://127.0.0.1:20128/v1".into(),
            api_key_env: None,
            id: format!("provider/model-{i:04}"),
            group: "provider".into(),
            context_length: Some(10000),
            cost: Cost::Unknown,
        })
        .collect();
    let start = std::time::Instant::now();
    let prefix = routes::filter(
        std::hint::black_box(&routes),
        "provider/model-49",
        FilterMode::Prefix,
    );
    let substring = routes::filter(std::hint::black_box(&routes), "-49", FilterMode::Substring);
    let elapsed = start.elapsed();
    println!("5,000 routes, prefix + substring: {elapsed:?}");
    assert_eq!(prefix.len(), 100);
    assert_eq!(substring.len(), 100);
    assert!(elapsed < Duration::from_millis(50));
}

#[test]
fn skills_front_matter_absent_multiline_bad_middle_empty_and_symlink_cycle() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let root = &cfg.skill_dirs[0];
    let mut reader = SkillsReader::default();
    assert!(reader.refresh(&cfg, NOW).items.is_empty());
    write(
        &root.join("a/SKILL.md"),
        "---\nname: Named\ndescription: |\n  first line\n  second line\n---\nsecret: body must not be parsed\n",
    );
    write(&root.join("b/SKILL.md"), "# No front matter\nbody");
    write(&root.join("bad/SKILL.md"), "---\nname: [broken\n---\n");
    std::os::unix::fs::symlink(root, root.join("a/cycle")).unwrap();
    let s = reader.refresh(&cfg, NOW);
    assert_eq!(s.items.len(), 2);
    assert_eq!(s.skipped, 1);
    assert_eq!(s.items[0].name, "Named");
    assert!(s.items[0].description.contains("second line"));
    assert_eq!(s.items[1].name, "b");
    assert!(s.items[1].description.is_empty());
    assert!(!format!("{s:?}").contains("body must not"));
}

#[test]
fn retrieval_noise_bad_middle_empty_failure_timeout_and_utf8_clip() {
    let cfg = SourcesConfig::default();
    let text = format!("{}éé", "a".repeat(599));
    let result = json!([{"docid":"one","snippet":text,"score":2.5,"line":7},null,{"docid":"two","snippet":"ok"}]);
    let runner = FakeCommandRunner::new([
        output(format!("[warning]\nnoise\n{result}\n")),
        Ok(CommandOutput {
            status: 2,
            ..Default::default()
        }),
        Err(SourceError::Timeout),
        output("[]"),
    ]);
    let mut reader = RetrievalReader::default();
    let first = reader.search(&runner, &cfg, "hello", Some("docs"), NOW);
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.skipped, 1);
    assert_eq!(first.items[0].snippet.len(), 599);
    assert_eq!(first.items[0].line, Some(7));
    for _ in 0..2 {
        let s = reader.search(&runner, &cfg, "hello", None, NOW);
        assert_eq!(s.items, first.items);
        assert!(s.error.is_some());
    }
    assert!(
        reader
            .search(&runner, &cfg, "hello", None, NOW)
            .items
            .is_empty()
    );
    assert_eq!(
        runner.calls()[0].args,
        vec!["search", "hello", "-n", "10", "--json", "-c", "docs"]
    );
}

#[test]
fn profiles_are_reexported_and_only_synthetic_directories_are_discovered() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    assert_eq!(profiles::discover(home).profiles.len(), 1);
    write(&home.join("profiles/good/config.yaml"), "model: synthetic");
    fs::create_dir_all(home.join("profiles/malformed")).unwrap();
    let result = profiles::discover(home);
    assert_eq!(result.profiles.len(), 2);
    assert_eq!(result.skipped.len(), 1);
}

#[test]
fn configuration_roundtrip_defaults_and_attention_sort() {
    let cfg = SourcesConfig::default();
    assert_eq!(
        SourcesConfig::from_toml(&cfg.to_toml().unwrap()).unwrap(),
        cfg
    );
    assert_eq!(
        SourcesConfig::from_toml("codex_limit = 3")
            .unwrap()
            .codex_limit,
        3
    );
    assert_eq!(cfg.boards, vec!["default"]);
    assert_eq!(cfg.exclude_boards, vec!["legal"]);
    let states = [
        ItemState::Unknown,
        ItemState::Cancelled,
        ItemState::Done,
        ItemState::Idle,
        ItemState::Waiting,
        ItemState::Running,
        ItemState::Blocked,
        ItemState::Failed,
        ItemState::NeedsYou,
    ];
    let mut rows: Vec<_> = states
        .iter()
        .enumerate()
        .map(|(i, s)| FleetItem {
            key: i.to_string(),
            source: SourceKind::HskTask,
            title: String::new(),
            state: *s,
            detail: String::new(),
            updated_ms: 1,
            attention: None,
            open_hint: None,
            model_evidence: None,
            parent: None,
            origin: Default::default(),
        })
        .collect();
    let mut newer = rows.last().unwrap().clone();
    newer.updated_ms = 2;
    rows.push(newer);
    attention_first(&mut rows);
    assert_eq!(rows[0].updated_ms, 2);
    assert_eq!(rows[0].state, ItemState::NeedsYou);
    assert_eq!(rows[2].state, ItemState::Failed);
    assert_eq!(rows.last().unwrap().state, ItemState::Unknown);
}

#[test]
fn backend_debug_never_exposes_synthetic_key_in_responses() {
    let secret = "synthetic-bearer-key-not-real";
    let http = FakeHttpGet::new([Ok(secret.as_bytes().to_vec())]);
    let command = FakeCommandRunner::new([output(secret)]);
    assert!(!format!("{http:?} {command:?} {:?}", RealHttpGet::default()).contains(secret));
    let error = RealHttpGet::default()
        .get("not-a-url", None, Duration::from_secs(1))
        .unwrap_err();
    assert!(!format!("{error:?} {error}").contains("not-a-url"));
}

#[test]
fn profiles_snapshot_preserves_items_on_directory_failure() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    write(&home.join("profiles/good/config.yaml"), "model: synthetic");
    let mut reader = profiles::ProfilesReader::default();
    let first = reader.refresh(home, NOW);
    assert_eq!(first.items.len(), 2);
    fs::rename(home.join("profiles"), home.join("old")).unwrap();
    write(&home.join("profiles"), "bad directory");
    let stale = reader.refresh(home, NOW + 1);
    assert!(stale.error.is_some());
    assert_eq!(stale.items, first.items);
}

#[test]
fn omh_source_failure_retains_cache_and_unknown_outcome_is_unknown() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let path = cfg.hermes_home.join("profiles/a/omh/runtime/dag/b/c.json");
    write(
        &path,
        json!({"nodes":[{"id":"x","attempts":[{"outcome":"future"}]}]}).to_string(),
    );
    let mut reader = OmhDagReader::default();
    let first = reader.refresh(&cfg, NOW);
    assert_eq!(first.items[1].state, ItemState::Unknown);
    fs::rename(
        cfg.hermes_home.join("profiles"),
        cfg.hermes_home.join("old"),
    )
    .unwrap();
    write(&cfg.hermes_home.join("profiles"), "not a directory");
    let stale = reader.refresh(&cfg, NOW);
    assert!(stale.error.is_some());
    assert_eq!(stale.items, first.items);
}

#[test]
fn skills_malformed_refresh_preserves_previous_metadata() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let path = cfg.skill_dirs[0].join("a/SKILL.md");
    write(&path, "---\nname: good\ndescription: first\n---\n");
    let mut reader = SkillsReader::default();
    let first = reader.refresh(&cfg, NOW);
    write(&path, "---\nname: [unterminated\n---\n");
    let stale = reader.refresh(&cfg, NOW);
    assert_eq!(stale.items, first.items);
    assert_eq!(stale.skipped, 1);
    fs::remove_file(&path).unwrap();
    assert!(reader.refresh(&cfg, NOW).items.is_empty());
}

#[test]
fn unreadable_ledger_still_reconciles_supervisor_death() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let dir = cfg.runs_root.join("r");
    write(&dir.join("run.jsonl"), "{\"type\":\"run_started\"}\n");
    write(&dir.join("supervisor.pid"), "42 99");
    let mut reader = RunsReader::new(&cfg.runs_root);
    assert_eq!(
        reader
            .refresh(
                &FakeLiveness {
                    alive: [(42, 99)].into()
                },
                NOW
            )
            .items[0]
            .state,
        ItemState::Running
    );
    fs::remove_file(dir.join("run.jsonl")).unwrap();
    let s = reader.refresh(&FakeLiveness::default(), NOW);
    assert_eq!(s.skipped, 1);
    assert_eq!(s.items[0].state, ItemState::Failed);
}

#[test]
fn malformed_dag_profile_does_not_hide_valid_profile() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    write(
        &cfg.hermes_home.join("profiles/bad/omh/runtime/dag"),
        "not a directory",
    );
    write(
        &cfg.hermes_home
            .join("profiles/good/omh/runtime/dag/run/state.json"),
        json!({"nodes":[{"id":"bad-attempt","attempts":[42]}]}).to_string(),
    );
    let s = OmhDagReader::default().refresh(&cfg, NOW);
    assert_eq!(s.skipped, 1);
    assert!(s.error.is_none());
    assert_eq!(s.items.len(), 2);
    assert_eq!(s.items[1].state, ItemState::Unknown);
}

#[test]
fn skills_root_failure_retains_cache_while_other_root_refreshes() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = config(tmp.path());
    cfg.skill_dirs.push(tmp.path().join("other"));
    write(
        &cfg.skill_dirs[0].join("one/SKILL.md"),
        "---\nname: one\n---\n",
    );
    write(
        &cfg.skill_dirs[1].join("two/SKILL.md"),
        "---\nname: two\n---\n",
    );
    let mut reader = SkillsReader::default();
    assert_eq!(reader.refresh(&cfg, NOW).items.len(), 2);
    fs::rename(&cfg.skill_dirs[0], tmp.path().join("old")).unwrap();
    write(&cfg.skill_dirs[0], "bad root");
    write(
        &cfg.skill_dirs[1].join("two/SKILL.md"),
        "---\nname: changed\n---\n",
    );
    let s = reader.refresh(&cfg, NOW);
    assert!(s.error.is_some());
    assert_eq!(s.skipped, 1);
    assert_eq!(s.items.len(), 2);
    assert!(s.items.iter().any(|s| s.name == "changed"));
}

#[test]
fn tmux_unique_title() {
    let runner = FakeCommandRunner::new([output("dev:3.1|editor|vim|42|1700000000\n")]);
    let s = TmuxReader::default().refresh(&runner, &SourcesConfig::default(), NOW);
    assert_eq!(s.items[0].title, "dev:3 editor");
    assert_eq!(s.items[0].detail, "vim");
}
#[test]
fn codex_project_title_and_short_id_provider() {
    let temp = TempDir::new().unwrap();
    let c = config(temp.path());
    rollout(
        &c,
        "2023/11/14",
        "title",
        r#"{"type":"session_meta","payload":{"id":"12345678-abcdef","cwd":"/work/my-project","model_provider":"openai"}}"#,
        0,
    );
    let s = CodexReader::default().refresh(&c, NOW);
    assert_eq!(s.items[0].title, "my-project");
    assert_eq!(s.items[0].detail, "12345678 openai");
}
#[test]
fn dag_outcomes_and_raw_unknown() {
    let temp = TempDir::new().unwrap();
    let c = config(temp.path());
    let path = c
        .hermes_home
        .join("profiles/test/omh/runtime/dag/test/g.json");
    let outcomes = [
        ("done", ItemState::Done),
        ("ok", ItemState::Done),
        ("success", ItemState::Done),
        ("failed", ItemState::Failed),
        ("error", ItemState::Failed),
        ("cancelled", ItemState::Cancelled),
        ("surprise", ItemState::Unknown),
    ];
    for (outcome, state) in outcomes {
        write(
            &path,
            json!({"updated_at":NOW,"nodes":[{"id":"a","attempts":[{"outcome":outcome}]}]})
                .to_string(),
        );
        let s = OmhDagReader::default().refresh(&c, NOW);
        let n = s.items.iter().find(|i| i.parent.is_some()).unwrap();
        assert_eq!(n.state, state, "{outcome}");
        if state == ItemState::Unknown {
            assert!(n.detail.contains(outcome));
        }
    }
}

#[test]
fn accepted_and_completed_last_attempts_are_done() {
    for outcome in ["accepted", "completed"] {
        assert_eq!(
            omh_dag::node_state(&json!({"attempts":[{"outcome":"failed"},{"outcome":outcome}]})),
            ItemState::Done
        );
    }
}

#[test]
fn board_catalog_tolerates_noise_and_never_lists_cards() {
    let runner = FakeCommandRunner::new([
        output(
            "Starting plugins...\nKanban Boards\nNAME  CARDS\n─────────\n  default\n  - engineering (active)\n  * legal\n│ research │ 3 │\nWarning: unavailable plugin\nTotal: 4 boards\n",
        ),
        Err(SourceError::Timeout),
    ]);
    let c = SourcesConfig::default();
    let mut reader = boards::BoardsReader::default();
    let s = reader.refresh(&runner, &c, NOW);
    // The private `legal` board never enters the catalog.
    assert_eq!(s.items, ["default", "engineering", "research"]);
    assert_eq!(runner.calls()[0].args, ["kanban", "boards", "list"]);
    let stale = reader.refresh(&runner, &c, NOW + 1);
    assert_eq!(stale.items, s.items);
    assert!(stale.error.is_some());
    assert!(
        runner
            .calls()
            .iter()
            .all(|c| c.args == ["kanban", "boards", "list"])
    );
}

#[test]
fn pricing_precedes_names_and_local_groups() {
    for id in ["cloud/m:free", "llamacpp/m", "freedom"] {
        assert_eq!(routes::classify_cost(id, &json!({"input": 1})), Cost::Paid);
    }
    assert_eq!(
        routes::classify_cost("freedom", &Value::Null),
        Cost::Unknown
    );
    assert_eq!(
        routes::classify_cost("cloud/m:free", &Value::Null),
        Cost::Free
    );
}

#[test]
fn boards_normalize_exclusions_and_reject_invalid_names() {
    for board in ["Legal", "legal ", " default", "", "-flag"] {
        let cfg = SourcesConfig {
            boards: vec![board.into()],
            ..Default::default()
        };
        let runner = FakeCommandRunner::new([output("[]")]);
        let s = KanbanReader::default().refresh(&runner, &cfg, NOW);
        assert!(runner.calls().is_empty(), "queried {board:?}");
        if board != "Legal" {
            assert!(s.error.is_some(), "no error for {board:?}");
        }
    }
}

fn private_config(root: &Path) -> SourcesConfig {
    let mut cfg = config(root);
    cfg.private_prefixes.push("Acme".into());
    // Synthetic owner prefixes; no personal identifier is a compiled default.
    cfg.private_prefixes
        .extend(["example-person".into(), "00-x-000".into()]);
    cfg
}
fn keys(items: &[FleetItem]) -> Vec<&str> {
    items.iter().map(|i| i.key.as_str()).collect()
}

#[test]
fn runs_skip_private_dirs_before_io_and_withhold_private_runs_tasks_and_counts() {
    let tmp = TempDir::new().unwrap();
    let cfg = private_config(tmp.path());
    let ledger = |run: &str, task: &str| {
        format!(
            "{{\"type\":\"run_started\",\"run_id\":\"{run}\"}}\nnoise\n{{\"type\":\"task_started\",\"task_id\":\"{task}\"}}\n"
        )
    };
    let root = &cfg.runs_root;
    write(&root.join("public/run.jsonl"), ledger("nightly", "t1"));
    write(&root.join("Legal-run/run.jsonl"), ledger("x", "t"));
    write(&root.join("ACME-run/run.jsonl"), ledger("x", "t"));
    // Unreadable if opened: a directory where the ledger should be.
    fs::create_dir_all(root.join("legal-broken/run.jsonl")).unwrap();
    write(&root.join("example-person-launch/launch.json"), "{}");
    write(&root.join("by-id/run.jsonl"), ledger("00-X-000-run", "t"));
    write(
        &root.join("by-task/run.jsonl"),
        ledger("ok", "Example-Person-task"),
    );
    let mut reader = RunsReader::new(root);
    reader.visibility(&cfg);
    let s = reader.refresh(&FakeLiveness::default(), NOW);
    let run = |name: &str| format!("runs:{}", root.join(name).display());
    let mut got = keys(&s.items);
    got.sort();
    let public_task = format!("{}:task:t1", run("public"));
    let mut want = vec![run("by-task"), run("public"), public_task.clone()];
    want.sort();
    assert_eq!(got, want);
    assert_eq!(s.skipped, 2, "noise lines of the two public ledgers only");
    assert_eq!(s.error, None);
    let public = s.items.iter().find(|i| i.key == run("public")).unwrap();
    assert_eq!(public.origin.path.as_deref(), Some("public"));
    assert_eq!(public.origin.session.as_deref(), Some("nightly"));
    assert!(reader.evidence(&public_task).is_some());
    assert!(
        reader
            .evidence(&format!("{}:task:Example-Person-task", run("by-task")))
            .is_none()
    );
    assert!(
        reader
            .evidence(&format!("{}:task:t", run("by-id")))
            .is_none()
    );
    // Without an explicit configuration the built-in prefixes still apply.
    let mut default = RunsReader::new(root);
    let s = default.refresh(&FakeLiveness::default(), NOW);
    assert!(s.items.iter().any(|i| i.key == run("ACME-run")));
    assert!(s.items.iter().all(|i| !i.key.contains("Legal-run")));
}

#[test]
fn task_spec_scope_survives_cached_and_degraded_refresh() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = config(tmp.path());
    let run = cfg.runs_root.join("public");
    write(
        &run.join("run.jsonl"),
        "{\"type\":\"run_started\",\"run_id\":\"public\"}\n{\"type\":\"task_started\",\"task_id\":\"opaque\"}\n",
    );
    let spec = json!({"workdir":"/work/public","metadata":{"board":"b","owner":"sample","profile":"operator","profile_name":"sensitive-tenant","memo":{"note":"CANARY_NO_OUTPUT"}}});
    write(&run.join("tasks/opaque/spec.json"), spec.to_string());
    let mut reader = RunsReader::new(&cfg.runs_root);
    reader.visibility(&cfg);
    let snapshot = reader.refresh(&FakeLiveness::default(), NOW);
    let task = snapshot
        .items
        .iter()
        .find(|item| item.source == SourceKind::HskTask)
        .unwrap();
    assert_eq!(task.origin.board.as_deref(), Some("b"));
    assert_eq!(task.origin.owner.as_deref(), Some("sample"));
    assert_eq!(task.origin.profile.as_deref(), Some("operator"));
    assert!(
        !serde_json::to_string(task)
            .unwrap()
            .contains("CANARY_NO_OUTPUT")
    );
    cfg.hermes_exclude_profiles.push("sensitive-tenant".into());
    reader.visibility(&cfg);
    fs::rename(&cfg.runs_root, tmp.path().join("unavailable")).unwrap();
    fs::write(&cfg.runs_root, "").unwrap();
    let stale = reader.refresh(&FakeLiveness::default(), NOW + 1);
    assert!(stale.error.is_some());
    assert!(stale.items.iter().all(|i| i.source != SourceKind::HskTask));
}

#[test]
fn tmux_private_sessions_and_windows_are_dropped_uncounted() {
    let runner = FakeCommandRunner::new([output(
        "dev:0.0|editor|vim|1|1699999999\nLegal:0.1|work|vim|2|1699999999\nops:1.0|Example-Person notes|vim|3|1699999999\nmalformed\n",
    )]);
    let cfg = SourcesConfig {
        private_prefixes: vec!["example-person".into()],
        ..SourcesConfig::default()
    };
    let s = TmuxReader::default().refresh(&runner, &cfg, NOW);
    assert_eq!(keys(&s.items), ["tmux:dev:0.0"]);
    assert_eq!(s.skipped, 1, "only the malformed line");
    assert_eq!(s.items[0].origin.session.as_deref(), Some("dev"));
    assert_eq!(s.items[0].origin.workspace.as_deref(), Some("editor"));
}

#[test]
fn kanban_private_boards_never_queried_and_private_cards_dropped() {
    let tmp = TempDir::new().unwrap();
    let cfg = SourcesConfig {
        boards: vec![
            "default".into(),
            "LEGAL-archive".into(),
            "acme".into(),
            " example-person".into(),
        ],
        ..private_config(tmp.path())
    };
    let runner = FakeCommandRunner::new([output(
        json!([
            {"id":"1","title":"Plain public card","status":"review","assignee":"coder",
             "project_id":"p1","workspace_path":"/w/app","session_id":"s1"},
            {"id":"2","title":"Plain","status":"blocked","assignee":"legal"},
            {"id":"3","title":"Plain","status":"review","tenant":"Example-Person"},
            {"id":"4","title":"Plain","status":"running","created_by":"legal-bot"},
            {"id":"5","title":"Plain","status":"review","project_id":"00-x-000-x"},
            {"id":"6","title":"Plain","status":"review","workspace_path":"/w/Legal-desk/x"},
            {"id":"7","title":"Plain","status":"review","session_id":"acme-session"},
            {"id":"","status":"todo"}
        ])
        .to_string(),
    )]);
    let s = KanbanReader::default().refresh(&runner, &cfg, NOW);
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].args,
        ["kanban", "--board", "default", "list", "--json"]
    );
    assert_eq!(keys(&s.items), ["kanban:default:1"]);
    assert_eq!(s.skipped, 1, "only the card without an id");
    let origin = &s.items[0].origin;
    assert_eq!(origin.board.as_deref(), Some("default"));
    assert_eq!(origin.profile.as_deref(), Some("coder"));
    assert_eq!(origin.project.as_deref(), Some("p1"));
    assert_eq!(origin.workspace.as_deref(), Some("/w/app"));
    assert_eq!(origin.session.as_deref(), Some("s1"));
    // The invalid private board is reported without its name.
    let error = s.error.unwrap();
    assert!(error.starts_with("invalid board name"), "{error}");
    assert!(!error.to_lowercase().contains("example-person"), "{error}");
}

#[test]
fn dags_skip_private_profiles_dirs_files_and_recorded_origins() {
    let tmp = TempDir::new().unwrap();
    let cfg = private_config(tmp.path());
    let profiles = cfg.hermes_home.join("profiles");
    let dag = |name: &str| json!({"name":name,"nodes":[{"id":"a","attempts":[]}]}).to_string();
    write(
        &profiles.join("dev/omh/runtime/dag/run/state.json"),
        json!({"name":"Plain","nodes":[{"id":"a","attempts":[]},{"id":"b","owner":"Acme-work","label":"Neutral"},{"id":"example-person-fixture"}]}).to_string(),
    );
    write(
        &profiles.join("Legal/omh/runtime/dag/run/state.json"),
        dag("Plain"),
    );
    write(
        &profiles.join("dev/omh/runtime/dag/example-person-dag/state.json"),
        dag("Plain"),
    );
    write(
        &profiles.join("dev/omh/runtime/dag/run/acme-plan.json"),
        dag("Plain"),
    );
    write(
        &profiles.join("dev/omh/runtime/dag/other/state.json"),
        json!({"name":"Plain","project":"/w/00-x-000","nodes":[{"id":"a"}]}).to_string(),
    );
    // A private non-directory entry would otherwise be counted as skipped.
    write(&profiles.join("example-person-file"), "x");
    let s = OmhDagReader::default().refresh(&cfg, NOW);
    let file = profiles.join("dev/omh/runtime/dag/run/state.json");
    let dag_key = format!("omh_dag:{}", file.display());
    assert_eq!(
        keys(&s.items),
        [dag_key.clone(), format!("{dag_key}:node:a")]
    );
    assert_eq!(s.skipped, 0);
    assert_eq!(s.error, None);
    assert_eq!(s.items[0].origin.scan_profile.as_deref(), Some("dev"));
    assert_eq!(s.items[0].origin.path.as_deref(), Some("run/state"));
    assert_eq!(s.items[1].origin, s.items[0].origin);
}

#[test]
fn codex_private_sessions_give_no_row_or_quota() {
    let tmp = TempDir::new().unwrap();
    let cfg = private_config(tmp.path());
    let meta = |id: &str, cwd: &str, quota: u32| {
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"{cwd}\"}}}}\n{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":{quota}}}}}}}}}\n"
        )
    };
    rollout(
        &cfg,
        "2023/11/14",
        "public",
        &meta("pub", "/w/app", 10),
        2_000,
    );
    rollout(
        &cfg,
        "2023/11/14",
        "cwd",
        &meta("c1", "/w/Legal-desk", 90),
        1_000,
    );
    rollout(&cfg, "2023/11/14", "id", &meta("acme-1", "/w/app", 80), 0);
    let mut reader = CodexReader::default();
    let s = reader.refresh(&cfg, NOW);
    assert_eq!(keys(&s.items), ["codex:pub"]);
    assert_eq!(s.skipped, 0);
    assert_eq!(reader.weekly_used_percent(), Some(10.0));
    assert_eq!(s.items[0].origin.project.as_deref(), Some("/w/app"));
}

#[test]
fn failed_refresh_cannot_republish_a_newly_private_tmux_session() {
    let tmp = TempDir::new().unwrap();
    let mut config = config(tmp.path());
    let runner = FakeCommandRunner::new([
        output("project:0.0|ops|shell|100|1700000000"),
        Err(SourceError::Decode("synthetic unavailable")),
    ]);
    let mut reader = TmuxReader::default();
    assert_eq!(reader.refresh(&runner, &config, NOW).items.len(), 1);
    config.private_prefixes.push("project".into());
    let stale = reader.refresh(&runner, &config, NOW + 5);
    assert!(stale.error.is_some());
    assert!(stale.items.is_empty());
    assert!(reader.items().is_empty());
}

#[test]
fn board_and_profile_catalogs_omit_private_names() {
    let runner = FakeCommandRunner::new([output("default\nAcme-board\nlegal\narchive\n")]);
    let tmp = TempDir::new().unwrap();
    let cfg = SourcesConfig {
        exclude_boards: vec!["archive".into()],
        ..private_config(tmp.path())
    };
    let s = boards::BoardsReader::default().refresh(&runner, &cfg, NOW);
    assert_eq!(
        s.items,
        ["archive", "default"],
        "explicit exclusions stay listed"
    );

    let home = tmp.path().join("home");
    for name in ["good", "Legal", "acme", "example-person-2"] {
        write(
            &home.join("profiles").join(name).join("config.yaml"),
            "model: synthetic",
        );
    }
    fs::create_dir_all(home.join("profiles/malformed")).unwrap();
    fs::create_dir_all(home.join("profiles/example-person-malformed")).unwrap();
    let mut reader = profiles::ProfilesReader::default();
    let s = reader.refresh_visible(&home, &cfg, NOW);
    let names: Vec<_> = s.items.iter().map(|p| p.name.to_lowercase()).collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.iter().any(|n| n == "good"));
    assert!(
        names
            .iter()
            .all(|n| !["legal", "acme", "example-person-2"].contains(&n.as_str()))
    );
    assert_eq!(s.skipped, 1, "only the public malformed profile");
    // The plain refresh applies the built-in policy.
    let s = profiles::ProfilesReader::default().refresh(&home, NOW);
    assert!(s.items.iter().any(|p| p.name == "acme"));
    assert!(s.items.iter().all(|p| p.name != "Legal"));
}

#[test]
fn private_lists_are_additive_and_only_the_explicit_flag_drops_defaults() {
    // Compiled defaults are generic only; personal identifiers come from configuration.
    assert_eq!(visibility::DEFAULT_PRIVATE_PREFIXES, ["legal"]);
    let old = SourcesConfig::from_toml("codex_limit = 3\nexclude_boards = ['x']").unwrap();
    assert!(old.private_prefixes.is_empty());
    assert!(!old.private_prefixes_replace_defaults);
    assert_eq!(old.exclude_boards, ["legal", "x"]);
    assert_eq!(old.hermes_exclude_profiles, ["legal"]);
    assert!(!visibility::allows_identifier(&old, "LEGAL"));
    assert!(visibility::allows_identifier(&old, "acme-1"));
    // The reviewer's scenario: adding one entry keeps every default active.
    for custom in [
        SourcesConfig::from_toml("private_prefixes = ['Acme']").unwrap(),
        SourcesConfig::default()
            .with_tui_sources("[sources]\nprivate_prefixes = ['Acme']")
            .unwrap(),
    ] {
        assert_eq!(custom.private_prefixes, ["Acme"]);
        assert!(!visibility::allows_identifier(&custom, "acme-1"));
        for default in visibility::DEFAULT_PRIVATE_PREFIXES {
            assert!(
                !visibility::allows_identifier(&custom, &format!("{default}-fixture")),
                "{default}"
            );
        }
        assert_eq!(
            visibility::effective_private_prefixes(&custom),
            ["acme", "legal"]
        );
        assert_eq!(
            SourcesConfig::from_toml(&custom.to_toml().unwrap()).unwrap(),
            custom
        );
    }
    // An empty list no longer disables the defaults.
    let empty = SourcesConfig::default()
        .with_tui_sources("[sources]\nprivate_prefixes = []")
        .unwrap();
    let empty_policy = Visibility::new(&empty);
    assert!(empty_policy.is_private("Legal-fixture"));
    assert!(!empty_policy.is_private("Example-Person-fixture"));
    assert!(!empty_policy.allows_profile("Legal"));
    assert!(!empty_policy.allows_board("LEGAL"));
    // Only the explicit flag drops the compiled prefixes.
    let replaced = SourcesConfig::default()
        .with_tui_sources(
            "[sources]\nprivate_prefixes = ['Sealed']\nprivate_prefixes_replace_defaults = true",
        )
        .unwrap();
    assert_eq!(
        visibility::effective_private_prefixes(&replaced),
        ["sealed"]
    );
    assert!(visibility::allows_identifier(&replaced, "legal-fixture"));
    assert!(!visibility::allows_identifier(&replaced, "sealed-1"));
    assert!(!Visibility::new(&replaced).allows_board("legal"));
    // Sibling exclusion lists are additive too, with their own explicit flag.
    let boards = SourcesConfig::default()
        .with_tui_sources(
            "[sources]\nexclude_boards = ['archive']\nhermes_exclude_profiles = ['Ops']",
        )
        .unwrap();
    assert_eq!(boards.exclude_boards, ["legal", "archive"]);
    assert_eq!(boards.hermes_exclude_profiles, ["legal", "Ops"]);
    let dropped = SourcesConfig::from_toml(
        "exclude_boards = ['archive']\nhermes_exclude_profiles = []\nexclusions_replace_defaults = true",
    )
    .unwrap();
    assert_eq!(dropped.exclude_boards, ["archive"]);
    assert!(dropped.hermes_exclude_profiles.is_empty());
}

#[test]
fn empty_personal_prefixes_produce_the_warning() {
    let warning = Some("no personal private prefixes configured");
    assert_eq!(
        visibility::personal_prefix_warning(&SourcesConfig::default()),
        warning
    );
    for input in ["private_prefixes = []", "private_prefixes = [' ', 'LEGAL']"] {
        let config = SourcesConfig::from_toml(input).unwrap();
        assert_eq!(
            visibility::personal_prefix_warning(&config),
            warning,
            "{input}"
        );
    }
    let configured = SourcesConfig::from_toml("private_prefixes = ['example-person']").unwrap();
    assert_eq!(visibility::personal_prefix_warning(&configured), None);
}

#[test]
fn skills_depth_and_first_line_limit() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    write(&cfg.skill_dirs[0].join("huge/SKILL.md"), "x".repeat(65537));
    write(
        &cfg.skill_dirs[0].join("a/b/c/d/e/f/g/SKILL.md"),
        "---\nname: too-deep\n---\n",
    );
    let s = SkillsReader::default().refresh(&cfg, NOW);
    assert!(s.items.is_empty(), "{:?}", s.items);
}

#[test]
fn ledgerless_launch_is_visible_failure() {
    let tmp = TempDir::new().unwrap();
    write(&tmp.path().join("run/launch.json"), "{}");
    write(&tmp.path().join("run/hsk.log"), "validation refused\n");
    let s = RunsReader::new(tmp.path()).refresh(&FakeLiveness::default(), NOW);
    assert_eq!(s.items.len(), 1);
    assert_eq!(s.items[0].state, ItemState::Failed);
    assert_eq!(s.items[0].attention.as_deref(), Some("did not start"));
    assert!(s.items[0].detail.contains("validation refused"));
}

#[test]
fn real_runner_exit_output_cap_and_reaps_leader() {
    let runner = RealCommandRunner;
    let out = runner
        .run(
            "/bin/sh",
            &["-c", "echo $$; echo stderr >&2; exit 7"],
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(out.status, 7);
    let pid: u32 = String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "unreaped child"
    );
    assert_eq!(out.stderr, b"stderr\n");
    let out = runner
        .run(
            "/bin/sh",
            &["-c", "head -c 9437184 /dev/zero; echo end >&2"],
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(out.status, 0);
    assert_eq!(out.stdout.len() + out.stderr.len(), 8 * 1024 * 1024);
}

#[test]
fn real_runner_timeout_kills_group_and_reaps_leader() {
    let temp = TempDir::new().unwrap();
    let record = temp.path().join("pids");
    let script = format!(
        "echo $$ > '{}'; /bin/sleep 30 & echo $! >> '{}'; wait",
        record.display(),
        record.display()
    );
    assert!(matches!(
        RealCommandRunner.run("/bin/sh", &["-c", &script], Duration::from_millis(150)),
        Err(SourceError::Timeout)
    ));
    let pids: Vec<u32> = fs::read_to_string(record)
        .unwrap()
        .lines()
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    assert!(
        !Path::new(&format!("/proc/{}", pids[0])).exists(),
        "leader zombie"
    );
    for pid in pids {
        // Group delivery is asynchronous: reaping the leader need not schedule the
        // descendant first. Wait only for that kernel transition, with a hard bound.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            let dead = fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| runs::parse_proc_stat(&s))
                .is_none_or(|(state, _)| matches!(state, 'Z' | 'X'));
            if dead {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "group child survived SIGKILL"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn codex_incremental_partial_lines_and_oversize() {
    let temp = TempDir::new().unwrap();
    let cfg = config(temp.path());
    let path = rollout(
        &cfg,
        "2023/11/14",
        "bounded",
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"one\"}}\n",
        0,
    );
    let mut reader = CodexReader::default();
    assert_eq!(reader.refresh(&cfg, NOW).items[0].key, "codex:one");
    let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(f, "{}", "x".repeat(1024 * 1024 + 1)).unwrap();
    write!(f, "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":42").unwrap();
    let first = reader.refresh(&cfg, NOW);
    assert_eq!(first.skipped, 1);
    assert_eq!(reader.weekly_used_percent(), None);
    writeln!(f, "}}}}}}}}").unwrap();
    reader.refresh(&cfg, NOW);
    assert_eq!(reader.weekly_used_percent(), Some(42.0));
}

#[test]
fn event_tail_drops_unrendered_payload_and_old_runs_are_not_opened() {
    let temp = TempDir::new().unwrap();
    let event = temp.path().join("events.jsonl");
    write(
        &event,
        format!(
            "{}\n",
            json!({"type":"model_response","ts":NOW,"payload":"x".repeat(100_000),"served_model":"model"})
        ),
    );
    let tail = EventTail::default().refresh(&event, 30, NOW);
    assert!(tail.items[0].get("payload").is_none());
    assert_eq!(tail.items[0]["served_model"], "model");
    let root = temp.path().join("runs");
    let run = root.join("old");
    write(&run.join("run.jsonl"), "malformed old ledger\n");
    set_modified(&run.join("run.jsonl"), NOW - 10 * 86_400_000);
    let mut reader = RunsReader::new(root);
    reader.max_age_days(2);
    let s = reader.refresh(&FakeLiveness::default(), NOW);
    assert!(s.items.is_empty());
    assert_eq!(s.skipped, 0, "old ledger was opened");
}

#[test]
fn rejected_done_task_needs_you_with_check_reason() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("run");
    write(
        &dir.join("run.jsonl"),
        concat!(
            "{\"type\":\"run_started\",\"run_id\":\"run\"}\n",
            "{\"type\":\"task_finished\",\"task_id\":\"t\",\"status\":\"done\",\"accepted\":false}\n",
            "{\"type\":\"run_finished\",\"failed\":0}\n"
        ),
    );
    write(
        &dir.join("tasks/t/acceptance.json"),
        r#"{"passed":false,"checks":[{"kind":"no_placeholders","passed":false,"reasons":["generic filler"]}]}"#,
    );
    let s = RunsReader::new(tmp.path()).refresh(&FakeLiveness::default(), NOW);
    let task = s
        .items
        .iter()
        .find(|i| i.source == SourceKind::HskTask)
        .unwrap();
    assert_eq!(task.state, ItemState::NeedsYou);
    assert_eq!(
        task.attention.as_deref(),
        Some("not accepted: generic filler")
    );
}

#[test]
fn inconclusive_and_cooldown_fleet() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("run");
    write(
        &dir.join("run.jsonl"),
        format!(
            "{}\n{}\n{}\n",
            json!({"type":"run_started","run_id":"run"}),
            json!({"type":"task_finished","task_id":"t","status":"done","accepted":null}),
            json!({"type":"task_blocked","task_id":"w","until_ms":NOW+38_000})
        ),
    );
    write(
        &dir.join("tasks/t/result.json"),
        r#"{"acceptance_note":"judge inconclusive: reply not understood"}"#,
    );
    let mut reader = RunsReader::new(tmp.path());
    let snapshot = reader.refresh(&FakeLiveness::default(), NOW);
    let task = snapshot.items.iter().find(|i| i.title == "t").unwrap();
    assert_eq!(task.state, ItemState::NeedsYou);
    assert_eq!(
        task.attention.as_deref(),
        Some("judge inconclusive: reply not understood")
    );
    let waiting = snapshot.items.iter().find(|i| i.title == "w").unwrap();
    assert_eq!(waiting.state, ItemState::Blocked);
    assert_eq!(
        waiting.attention.as_deref(),
        Some("cooling down 38s (rate limited)")
    );
    let snapshot = reader.refresh(&FakeLiveness::default(), NOW + 2000);
    assert_eq!(
        snapshot
            .items
            .iter()
            .find(|i| i.title == "w")
            .unwrap()
            .attention
            .as_deref(),
        Some("cooling down 36s (rate limited)")
    );
}
