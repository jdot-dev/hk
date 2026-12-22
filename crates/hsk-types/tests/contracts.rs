use std::fmt::Debug;

use hsk_types::*;
use serde::{Serialize, de::DeserializeOwned, ser::SerializeMap};
use serde_json::{Value, json};

const TASK_JSON: &str = include_str!("../examples/task.example.json");
const TASK_TOML: &str = include_str!("../examples/task.example.toml");

const WORKDIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");

fn example(input: &str) -> String {
    input.replace(
        r#""/replace/with/private/workdir""#,
        &serde_json::to_string(WORKDIR).unwrap(),
    )
}

fn spec() -> TaskSpec {
    TaskSpec::from_json_str(&example(TASK_JSON)).unwrap()
}

fn usage() -> Usage {
    Usage {
        prompt_tokens: 10,
        completion_tokens: 4,
        total_tokens: 14,
    }
}

fn worker() -> WorkerInfo {
    WorkerInfo {
        kind: WorkerKind::Leaf,
        version: "0.0.1".into(),
        pid: 42,
        host: "test-host".into(),
    }
}

fn result() -> TaskResult {
    TaskResult {
        acceptance_note: None,
        accepted: None,
        acceptance_usage: Default::default(),
        task_id: "task".into(),
        status: Status::Failed,
        final_text: Some("partial output".into()),
        turns: 2,
        usage: usage(),
        started_at: "2024-01-01T00:00:00.000Z".into(),
        ended_at: "2024-01-01T00:00:01.000Z".into(),
        wall_ms: 1000,
        error: Some(ErrorInfo {
            retry_after_ms: None,
            kind: "timeout".into(),
            message: "synthetic failure".into(),
            retryable: true,
        }),
        served_models: vec![],
        files_written: vec!["answer.txt".into()],
    }
}

fn roundtrip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) {
    let encoded = serde_json::to_string(value).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&encoded).unwrap(), value);
    let mut object = serde_json::to_value(value).unwrap();
    if let Value::Object(fields) = &mut object {
        fields.insert("future_field".into(), json!({"nested": [1, null, true]}));
        assert_eq!(&serde_json::from_value::<T>(object).unwrap(), value);
    }
}

#[test]
fn every_struct_roundtrips_and_ignores_unknown_fields() {
    let spec = spec();
    roundtrip(&spec);
    roundtrip(&spec.policy);
    roundtrip(&spec.route);
    roundtrip(&spec.limits);
    roundtrip(&Limits::default());
    roundtrip(&usage());
    roundtrip(&worker());
    let result = result();
    roundtrip(&result);
    roundtrip(result.error.as_ref().unwrap());
    roundtrip(&Receipt {
        accepted: None,
        served_models: vec![],
        schema: "hsk.receipt.v1".into(),
        task_id: "task".into(),
        run_id: "run".into(),
        attempt: 1,
        worker: worker(),
        route: spec.route,
        spec_sha256: sha256_hex(canonical_json(&spec.policy).as_bytes()),
        policy_sha256: sha256_hex(b"policy"),
        result_sha256: sha256_hex(canonical_json(&result).as_bytes()),
        status: result.status,
        exit_code: 1,
        usage: usage(),
        started_at: result.started_at,
        ended_at: result.ended_at,
        wall_ms: 1000,
    });
}

#[test]
fn plain_enums_have_exact_wire_spellings_and_exit_codes() {
    for (tool, spelling) in [
        (ToolName::ReadFile, "read_file"),
        (ToolName::WriteFile, "write_file"),
        (ToolName::ListDir, "list_dir"),
        (ToolName::Search, "search"),
    ] {
        assert_eq!(
            serde_json::to_string(&tool).unwrap(),
            format!("\"{spelling}\"")
        );
        roundtrip(&tool);
    }
    for (status, spelling, code) in [
        (Status::Done, "done", 0),
        (Status::Failed, "failed", 1),
        (Status::Cancelled, "cancelled", 130),
        (Status::TimedOut, "timed_out", 124),
        (Status::BudgetExceeded, "budget_exceeded", 3),
        (Status::MaxTurns, "max_turns", 4),
    ] {
        assert_eq!(
            serde_json::to_string(&status).unwrap(),
            format!("\"{spelling}\"")
        );
        assert_eq!(status.exit_code(), code);
        roundtrip(&status);
    }
    for (kind, spelling) in [
        (WorkerKind::Leaf, "leaf"),
        (WorkerKind::Hermes, "hermes"),
        (WorkerKind::External, "external"),
    ] {
        assert_eq!(
            serde_json::to_string(&kind).unwrap(),
            format!("\"{spelling}\"")
        );
        roundtrip(&kind);
    }
    assert!(serde_json::from_str::<ToolName>("\"ReadFile\"").is_err());
    assert!(serde_json::from_str::<Status>("\"unknown\"").is_err());
    assert!(serde_json::from_str::<WorkerKind>("\"Leaf\"").is_err());
}

#[test]
fn worker_events_have_exact_internal_tags_and_fields() {
    let events = [
        (
            WorkerEvent::Started {
                ts: "ts".into(),
                task_id: "task".into(),
                worker: worker(),
            },
            r#"{"type":"started","ts":"ts","task_id":"task","worker":{"kind":"leaf","version":"0.0.1","pid":42,"host":"test-host"}}"#,
        ),
        (
            WorkerEvent::ModelRequest {
                ts: "ts".into(),
                task_id: "task".into(),
                turn: 1,
                messages: 2,
            },
            r#"{"type":"model_request","ts":"ts","task_id":"task","turn":1,"messages":2}"#,
        ),
        (
            WorkerEvent::ModelResponse {
                served_model: None,
                accounting: None,
                ts: "ts".into(),
                task_id: "task".into(),
                turn: 1,
                usage: usage(),
                finish_reason: "stop".into(),
                latency_ms: 25,
            },
            r#"{"type":"model_response","ts":"ts","task_id":"task","turn":1,"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14},"finish_reason":"stop","latency_ms":25}"#,
        ),
        (
            WorkerEvent::ToolCall {
                ts: "ts".into(),
                task_id: "task".into(),
                turn: 1,
                tool: ToolName::ReadFile,
                args_sha256: "digest".into(),
            },
            r#"{"type":"tool_call","ts":"ts","task_id":"task","turn":1,"tool":"read_file","args_sha256":"digest"}"#,
        ),
        (
            WorkerEvent::ToolResult {
                ts: "ts".into(),
                task_id: "task".into(),
                turn: 1,
                tool: ToolName::ReadFile,
                ok: true,
                bytes: 12,
            },
            r#"{"type":"tool_result","ts":"ts","task_id":"task","turn":1,"tool":"read_file","ok":true,"bytes":12}"#,
        ),
        (
            WorkerEvent::ToolRejected {
                ts: "ts".into(),
                task_id: "task".into(),
                turn: 1,
                name: "unknown".into(),
                reason: "unknown tool".into(),
            },
            r#"{"type":"tool_rejected","ts":"ts","task_id":"task","turn":1,"name":"unknown","reason":"unknown tool"}"#,
        ),
        (
            WorkerEvent::Finished {
                ts: "ts".into(),
                task_id: "task".into(),
                status: Status::Done,
            },
            r#"{"type":"finished","ts":"ts","task_id":"task","status":"done"}"#,
        ),
    ];
    for (event, expected) in events {
        assert_eq!(serde_json::to_string(&event).unwrap(), expected);
        roundtrip(&event);
    }
}

#[test]
fn ledger_entries_have_exact_internal_tags_and_fields() {
    let entries = [
        (
            LedgerEntry::RunStarted {
                seq: 0,
                ts: "ts".into(),
                run_id: "run".into(),
                tasks: 3,
                concurrency: 2,
                mode: "inproc".into(),
            },
            r#"{"type":"run_started","seq":0,"ts":"ts","run_id":"run","tasks":3,"concurrency":2,"mode":"inproc"}"#,
        ),
        (
            LedgerEntry::TaskQueued {
                seq: 0,
                ts: "ts".into(),
                run_id: "run".into(),
                task_id: "task".into(),
            },
            r#"{"type":"task_queued","seq":0,"ts":"ts","run_id":"run","task_id":"task"}"#,
        ),
        (
            LedgerEntry::TaskStarted {
                seq: 0,
                ts: "ts".into(),
                run_id: "run".into(),
                task_id: "task".into(),
                attempt: 1,
            },
            r#"{"type":"task_started","seq":0,"ts":"ts","run_id":"run","task_id":"task","attempt":1}"#,
        ),
        (
            LedgerEntry::TaskFinished {
                accepted: None,
                seq: 0,
                ts: "ts".into(),
                run_id: "run".into(),
                task_id: "task".into(),
                attempt: 1,
                status: Status::Failed,
                wall_ms: 25,
            },
            r#"{"type":"task_finished","accepted":null,"seq":0,"ts":"ts","run_id":"run","task_id":"task","attempt":1,"status":"failed","wall_ms":25}"#,
        ),
        (
            LedgerEntry::RunFinished {
                seq: 0,
                ts: "ts".into(),
                run_id: "run".into(),
                done: 2,
                failed: 1,
                wall_ms: 30,
            },
            r#"{"type":"run_finished","seq":0,"ts":"ts","run_id":"run","done":2,"failed":1,"wall_ms":30}"#,
        ),
    ];
    for (entry, expected) in entries {
        assert_eq!(serde_json::to_string(&entry).unwrap(), expected);
        roundtrip(&entry);
    }
}

#[test]
fn specification_errors_roundtrip_with_exact_tags() {
    for (error, encoded) in [
        (SpecError::InvalidId, r#"{"type":"invalid_id"}"#),
        (SpecError::EmptyPrompt, r#"{"type":"empty_prompt"}"#),
        (SpecError::ZeroMaxTurns, r#"{"type":"zero_max_turns"}"#),
        (
            SpecError::ZeroWallClockSecs,
            r#"{"type":"zero_wall_clock_secs"}"#,
        ),
        (
            SpecError::WorkdirNotAbsolute,
            r#"{"type":"workdir_not_absolute"}"#,
        ),
        (
            SpecError::WorkdirNotDirectory,
            r#"{"type":"workdir_not_directory"}"#,
        ),
        (
            SpecError::InvalidResultFile,
            r#"{"type":"invalid_result_file"}"#,
        ),
        (
            SpecError::Json {
                message: "bad".into(),
            },
            r#"{"type":"json","message":"bad"}"#,
        ),
        (
            SpecError::Toml {
                message: "bad".into(),
            },
            r#"{"type":"toml","message":"bad"}"#,
        ),
    ] {
        assert_eq!(serde_json::to_string(&error).unwrap(), encoded);
        roundtrip(&error);
        assert!(!error.to_string().is_empty());
    }
}

#[test]
fn example_tasks_load_validate_and_agree() {
    let json = TaskSpec::from_json_str(&example(TASK_JSON)).unwrap();
    let toml = TaskSpec::from_toml_str(&example(TASK_TOML)).unwrap();
    assert_eq!(json, toml);
    assert_eq!(json.validate(), Ok(()));
    assert_eq!(toml.validate(), Ok(()));
    let policy_toml = toml::to_string(&json.policy).unwrap();
    assert_eq!(Policy::from_toml_str(&policy_toml).unwrap(), json.policy);
    let wire = serde_json::to_value(&json).unwrap();
    assert_eq!(wire["workdir"], WORKDIR);
    assert!(wire.get("result_file").is_none());
    assert!(!json.tools.contains(&ToolName::WriteFile));

    let mut with_output = json;
    with_output.result_file = Some("summary.txt".into());
    assert_eq!(
        serde_json::to_value(with_output).unwrap()["result_file"],
        "summary.txt"
    );
    assert_eq!(
        serde_json::to_value(result()).unwrap()["files_written"],
        json!(["answer.txt"])
    );
}

#[test]
fn options_collections_and_limits_default_and_omit_as_specified() {
    let mut value = serde_json::to_value(spec()).unwrap();
    for key in ["result_file", "tools", "metadata"] {
        value.as_object_mut().unwrap().remove(key);
    }
    for key in ["tool_descriptions", "temperature", "max_output_tokens"] {
        value["policy"].as_object_mut().unwrap().remove(key);
    }
    value["route"]
        .as_object_mut()
        .unwrap()
        .remove("api_key_env");
    value["limits"] = json!({});
    let minimal: TaskSpec = serde_json::from_value(value).unwrap();
    assert_eq!(minimal.result_file, None);
    assert!(minimal.tools.is_empty());
    assert!(minimal.metadata.is_empty());
    assert!(minimal.policy.tool_descriptions.is_empty());
    assert_eq!(minimal.policy.temperature, None);
    assert_eq!(minimal.policy.max_output_tokens, None);
    assert_eq!(minimal.route.api_key_env, None);
    assert_eq!(minimal.limits, Limits::default());
    assert_eq!(minimal.limits.max_turns, 12);
    assert_eq!(minimal.limits.wall_clock_secs, 300);
    assert_eq!(minimal.limits.max_tool_output_bytes, 65536);
    assert_eq!(minimal.limits.token_budget, None);
    let wire = serde_json::to_value(&minimal).unwrap();
    assert!(wire.get("result_file").is_none());
    assert!(wire["policy"].get("temperature").is_none());
    assert!(wire["policy"].get("max_output_tokens").is_none());
    assert!(wire["route"].get("api_key_env").is_none());
    assert!(wire["limits"].get("token_budget").is_none());
    assert_eq!(wire["tools"], json!([]));
    assert_eq!(wire["metadata"], json!({}));
    assert_eq!(wire["policy"]["tool_descriptions"], json!({}));
    roundtrip(&minimal);
    assert_eq!(
        TaskSpec::from_toml_str(&toml::to_string(&minimal).unwrap()).unwrap(),
        minimal
    );

    let mut result = serde_json::to_value(result()).unwrap();
    for key in ["final_text", "error", "files_written"] {
        result.as_object_mut().unwrap().remove(key);
    }
    let result: TaskResult = serde_json::from_value(result).unwrap();
    assert_eq!(result.final_text, None);
    assert_eq!(result.error, None);
    assert!(result.files_written.is_empty());
    roundtrip(&result);
    let wire = serde_json::to_value(result).unwrap();
    assert!(wire.get("final_text").is_none());
    assert!(wire.get("error").is_none());

    let limits: Limits = serde_json::from_str(r#"{"max_turns":2}"#).unwrap();
    assert_eq!(
        limits,
        Limits {
            max_turns: 2,
            ..Limits::default()
        }
    );
    let limits: Limits = toml::from_str("wall_clock_secs = 9").unwrap();
    assert_eq!(
        limits,
        Limits {
            wall_clock_secs: 9,
            ..Limits::default()
        }
    );
    let policy =
        Policy::from_toml_str("name = 'minimal'\nsystem_prompt = 'instructions'\nfuture = 1")
            .unwrap();
    assert!(policy.tool_descriptions.is_empty());
    assert_eq!(policy.temperature, None);
    assert_eq!(policy.max_output_tokens, None);
    assert!(Policy::from_toml_str("name = 'missing prompt'").is_err());
    assert!(Policy::from_toml_str("system_prompt = 'missing name'").is_err());
}

#[test]
fn explicit_null_options_are_accepted() {
    let mut task = serde_json::to_value(spec()).unwrap();
    task["result_file"] = Value::Null;
    task["policy"]["temperature"] = Value::Null;
    task["policy"]["max_output_tokens"] = Value::Null;
    task["route"]["api_key_env"] = Value::Null;
    task["limits"]["token_budget"] = Value::Null;
    let task: TaskSpec = serde_json::from_value(task).unwrap();
    assert_eq!(task.result_file, None);
    assert_eq!(task.policy.temperature, None);
    assert_eq!(task.policy.max_output_tokens, None);
    assert_eq!(task.route.api_key_env, None);
    assert_eq!(task.limits.token_budget, None);
    let mut result = serde_json::to_value(result()).unwrap();
    result["final_text"] = Value::Null;
    result["error"] = Value::Null;
    let result: TaskResult = serde_json::from_value(result).unwrap();
    assert_eq!(result.final_text, None);
    assert_eq!(result.error, None);
}

#[test]
fn validation_rejects_each_invalid_identifier_case() {
    for id in ["", "bad id", "slash/name", "é", "line\n", &"x".repeat(65)] {
        let mut task = spec();
        task.id = id.into();
        assert_eq!(task.validate(), Err(SpecError::InvalidId), "{id:?}");
    }
    for id in ["a", "AZaz09_.-", &"x".repeat(64)] {
        let mut task = spec();
        task.id = id.into();
        assert_eq!(task.validate(), Ok(()));
    }
}

#[test]
fn validation_rejects_empty_prompts_and_zero_limits() {
    for prompt in ["", " \n\t"] {
        let mut task = spec();
        task.prompt = prompt.into();
        assert_eq!(task.validate(), Err(SpecError::EmptyPrompt));
    }
    let mut task = spec();
    task.limits.max_turns = 0;
    assert_eq!(task.validate(), Err(SpecError::ZeroMaxTurns));
    task.limits.max_turns = 1;
    task.limits.wall_clock_secs = 0;
    assert_eq!(task.validate(), Err(SpecError::ZeroWallClockSecs));
    task.limits.wall_clock_secs = 1;
    task.limits.token_budget = Some(0);
    task.limits.max_tool_output_bytes = 0;
    assert_eq!(task.validate(), Ok(()));
}

#[test]
fn validation_rejects_invalid_workdirs_and_result_paths() {
    let mut task = spec();
    task.workdir = "relative".into();
    assert_eq!(task.validate(), Err(SpecError::WorkdirNotAbsolute));
    task.workdir = "".into();
    assert_eq!(task.validate(), Err(SpecError::WorkdirNotAbsolute));
    // A child of a known regular file cannot be an existing directory.
    let source_file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    task.workdir = source_file.join("missing");
    assert_eq!(task.validate(), Err(SpecError::WorkdirNotDirectory));
    task.workdir = source_file;
    assert_eq!(task.validate(), Err(SpecError::WorkdirNotDirectory));
    task.workdir = std::env::temp_dir();
    for path in [
        "/absolute.txt",
        "..",
        "../escape",
        "nested/../escape",
        "nested/..",
    ] {
        task.result_file = Some(path.into());
        assert_eq!(task.validate(), Err(SpecError::InvalidResultFile), "{path}");
    }
    for path in ["answer.txt", "nested/answer.txt", "./answer.txt", "..safe"] {
        task.result_file = Some(path.into());
        assert_eq!(task.validate(), Ok(()));
    }
    task.result_file = None;
    assert_eq!(task.validate(), Ok(()));
}

#[test]
fn loaders_return_typed_decode_and_validation_errors() {
    assert!(matches!(
        TaskSpec::from_json_str("{"),
        Err(SpecError::Json { .. })
    ));
    assert!(matches!(
        TaskSpec::from_toml_str("["),
        Err(SpecError::Toml { .. })
    ));
    assert!(matches!(
        Policy::from_toml_str("["),
        Err(SpecError::Toml { .. })
    ));
    let mut task = spec();
    task.id = "invalid/id".into();
    assert_eq!(
        TaskSpec::from_json_str(&serde_json::to_string(&task).unwrap()),
        Err(SpecError::InvalidId)
    );
    assert_eq!(
        TaskSpec::from_toml_str(&toml::to_string(&task).unwrap()),
        Err(SpecError::InvalidId)
    );
    let toml = format!("future_field = 'ignored'\n{}", example(TASK_TOML));
    assert_eq!(TaskSpec::from_toml_str(&toml).unwrap(), spec());
}

// Emit entries in the supplied order so the test exercises real insertion-order differences.
struct OrderedObject(Vec<(&'static str, Value)>);

impl Serialize for OrderedObject {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

#[test]
fn canonical_json_sorts_keys_recursively_without_changing_array_order() {
    let forward = OrderedObject(vec![
        ("a", json!([{"z": 3, "a": 2}, "space here", 1])),
        ("z", json!({"y": null, "b": true})),
    ]);
    let reverse = OrderedObject(forward.0.iter().rev().cloned().collect());
    let expected = r#"{"a":[{"a":2,"z":3},"space here",1],"z":{"b":true,"y":null}}"#;
    assert_eq!(canonical_json(&forward), expected);
    assert_eq!(canonical_json(&reverse), expected);
    assert_eq!(canonical_json(&json!("a\nb\"c")), r#""a\nb\"c""#);
    assert_eq!(canonical_json(&json!(null)), "null");
    assert_eq!(canonical_json(&42), "42");
}

#[test]
fn sha256_matches_known_vectors() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn current_timestamp_has_utc_millisecond_format() {
    let timestamp = now_rfc3339();
    assert_eq!(timestamp.len(), 24);
    for (index, byte) in timestamp.bytes().enumerate() {
        match index {
            4 | 7 => assert_eq!(byte, b'-'),
            10 => assert_eq!(byte, b'T'),
            13 | 16 => assert_eq!(byte, b':'),
            19 => assert_eq!(byte, b'.'),
            23 => assert_eq!(byte, b'Z'),
            _ => assert!(byte.is_ascii_digit()),
        }
    }
    assert!((1..=12).contains(&timestamp[5..7].parse::<u32>().unwrap()));
    assert!((1..=31).contains(&timestamp[8..10].parse::<u32>().unwrap()));
    assert!(timestamp[11..13].parse::<u32>().unwrap() < 24);
    assert!(timestamp[14..16].parse::<u32>().unwrap() < 60);
    assert!(timestamp[17..19].parse::<u32>().unwrap() < 60);
}

#[test]
fn amended_identifiers_and_result_paths_are_rejected() {
    for id in [".", "..", ".hidden", "-option"] {
        let mut task = spec();
        task.id = id.into();
        assert!(task.validate().is_err(), "accepted id {id}");
    }
}

#[test]
fn empty_result_paths_are_rejected() {
    for path in ["", ".", "./"] {
        let mut task = spec();
        task.result_file = Some(path.into());
        assert!(task.validate().is_err(), "accepted path {path:?}");
    }
}

#[test]
fn temperature_digest_matches_serialized_spec() {
    let mut task = spec();
    task.policy.temperature = Some(0.7);
    let disk: Value = serde_json::from_str(&serde_json::to_string(&task).unwrap()).unwrap();
    assert_eq!(canonical_json(&task), canonical_json(&disk));
}

#[cfg(unix)]
#[test]
fn non_utf8_paths_are_rejected_before_serialization() {
    use std::os::unix::ffi::OsStringExt;
    let mut task = spec();
    task.result_file = Some(std::ffi::OsString::from_vec(vec![0xff]).into());
    assert!(task.validate().is_err());
    task.result_file = None;
    let dir = tempfile::tempdir().unwrap();
    task.workdir = dir.path().join(std::ffi::OsString::from_vec(vec![0xff]));
    std::fs::create_dir(&task.workdir).unwrap();
    assert!(task.validate().is_err());
}

#[test]
fn dependency_defaults_and_validation() {
    let original = spec();
    let mut value = serde_json::to_value(&original).unwrap();
    value.as_object_mut().unwrap().remove("depends_on");
    value.as_object_mut().unwrap().remove("context_from_deps");
    let decoded: TaskSpec = serde_json::from_value(value.clone()).unwrap();
    let encoded = serde_json::to_value(decoded).unwrap();
    assert_eq!(encoded["depends_on"], serde_json::json!([]));
    assert_eq!(encoded["context_from_deps"], true);
    for bad in [original.id.as_str(), "../escape", "", ".", "-bad"] {
        value["depends_on"] = serde_json::json!([bad]);
        let decoded: TaskSpec = serde_json::from_value(value.clone()).unwrap();
        assert!(decoded.validate().is_err(), "accepted {bad}");
    }
}
