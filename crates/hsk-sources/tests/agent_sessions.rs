//! Synthetic-fixture tests for the Claude Code, Hermes and OMP session readers.
use hsk_sources::{
    ClaudeReader, CommandOutput, FakeCommandRunner, HermesSessionsReader, ItemState, OmpReader,
    SourceKind, SourcesConfig,
    agent_sessions::{self, SNIPPET_CHARS, TAIL_BYTES},
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::TempDir;

const NOW: u64 = 1_700_000_000_000;
const DAY: u64 = 86_400_000;

fn config(root: &Path) -> SourcesConfig {
    SourcesConfig {
        hermes_home: root.join("hermes"),
        claude_projects: root.join("claude/projects"),
        omp_sessions: root.join("omp/sessions"),
        // Synthetic owner prefixes; no personal identifier is a compiled default.
        private_prefixes: vec!["example-person".into(), "00-x-000".into()],
        ..SourcesConfig::for_home(root)
    }
}
fn write(path: &Path, text: impl AsRef<[u8]>, age_ms: u64) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    set_age(path, age_ms);
    path.to_path_buf()
}
fn set_age(path: &Path, age_ms: u64) {
    fs::File::options()
        .append(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(NOW - age_ms))
        .unwrap();
}
fn jsonl(lines: &[serde_json::Value]) -> String {
    lines.iter().map(|l| format!("{l}\n")).collect()
}
fn claude_assistant(session: &str, text: &str) -> serde_json::Value {
    json!({"type":"assistant","sessionId":session,"cwd":"/work/alpha","isSidechain":false,
        "timestamp":"2023-11-14T22:13:20Z","unknown_field":{"nested":[1,2]},
        "message":{"role":"assistant","model":"model-a","content":[
            {"type":"thinking","thinking":"not shown"},{"type":"text","text":text}]}})
}

#[test]
fn claude_happy_path_filters_and_states() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let projects = &cfg.claude_projects;
    let long = "word ".repeat(100);
    write(
        &projects.join("-work-alpha/s-live.jsonl"),
        format!(
            "{}not json at all\n{}{}{}",
            jsonl(&[
                json!({"type":"user","sessionId":"s-live","cwd":"/work/alpha",
                "message":{"role":"user","content":"question"}})
            ]),
            jsonl(&[claude_assistant("s-live", "first answer")]),
            jsonl(&[
                claude_assistant("s-live", &long),
                // Sidechain and request-dump records never override the main thread.
                json!({"type":"assistant","isSidechain":true,"message":{"model":"side","content":"side"}}),
                json!({"type":"api-request-blob","message":{"role":"assistant","content":"dump"}}),
                json!({"type":"assistant","message":{"model":"<synthetic>","content":[]}}),
            ]),
            // Trailing unterminated partial line is tolerated without counting.
            "{\"type\":\"assist"
        ),
        5_000,
    );
    // No sessionId/cwd: id falls back to the stem, project to the decoded folder name.
    write(
        &projects.join("-work-beta/s-idle.jsonl"),
        jsonl(&[json!({"type":"assistant","message":{"model":"model-b","content":"done"}})]),
        DAY / 2,
    );
    write(
        &projects.join("-work-old/s-old.jsonl"),
        jsonl(&[claude_assistant("s-old", "x")]),
        3 * DAY,
    );
    // Files at the wrong depth, other extensions and symlinks are ignored.
    write(
        &projects.join("-work-alpha/s-live/subagents/agent.jsonl"),
        jsonl(&[claude_assistant("sub", "x")]),
        1_000,
    );
    write(&projects.join("-work-alpha/notes.txt"), "x", 1_000);
    let outside = write(
        &tmp.path().join("outside/secret.jsonl"),
        jsonl(&[claude_assistant("linked", "x")]),
        1_000,
    );
    std::os::unix::fs::symlink(&outside, projects.join("-work-alpha/link.jsonl")).unwrap();
    std::os::unix::fs::symlink(outside.parent().unwrap(), projects.join("-work-linked-dir"))
        .unwrap();

    let mut reader = ClaudeReader::default();
    let snap = reader.refresh(&cfg, NOW);
    assert_eq!(snap.error, None);
    assert_eq!(snap.skipped, 1, "only the non-JSON line is counted");
    let keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(keys, ["claude:s-live", "claude:s-idle"]);

    let live = &reader.sessions()[0];
    assert_eq!(live.source, SourceKind::Claude);
    assert_eq!(live.project, "/work/alpha");
    assert_eq!(live.model.as_deref(), Some("model-a"));
    let snippet = live.snippet.as_deref().unwrap();
    assert!(snippet.starts_with("word word"));
    assert!(snippet.ends_with('…'));
    assert_eq!(snippet.chars().count(), SNIPPET_CHARS + 1);
    assert!(live.live);
    let item = &snap.items[0];
    assert_eq!(item.state, ItemState::Running);
    assert_eq!(item.title, "alpha");
    assert_eq!(item.updated_ms, NOW - 5_000);
    assert!(item.detail.starts_with("s-live model-a · word"));
    assert_eq!(
        item.open_hint.as_deref(),
        Some("cd '/work/alpha' && claude --resume 's-live'")
    );

    let idle = &reader.sessions()[1];
    assert_eq!(idle.project, "/work/beta");
    assert_eq!(idle.snippet.as_deref(), Some("done"));
    assert_eq!(snap.items[1].state, ItemState::Idle);
    assert_eq!(reader.items(), snap.items.as_slice());

    // Limit keeps the newest only.
    let small = SourcesConfig {
        agent_limit: 1,
        ..cfg.clone()
    };
    let snap = ClaudeReader::default().refresh(&small, NOW);
    assert_eq!(snap.items.len(), 1);
    assert_eq!(snap.items[0].key, "claude:s-live");
}

#[test]
fn claude_change_detection_and_failure_retention() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let path = write(
        &cfg.claude_projects.join("-p/s1.jsonl"),
        jsonl(&[claude_assistant("s1", "one")]),
        1_000,
    );
    let mut reader = ClaudeReader::default();
    assert_eq!(
        reader.refresh(&cfg, NOW).items[0].detail,
        "s1 model-a · one"
    );
    // Appending changes length and mtime, so the file is re-read.
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str(&jsonl(&[claude_assistant("s1", "two")]));
    write(&path, text, 500);
    let snap = reader.refresh(&cfg, NOW);
    assert_eq!(snap.items[0].detail, "s1 model-a · two");
    // Later refresh with no file change recomputes liveness only.
    let snap = reader.refresh(&cfg, NOW + 10 * 60_000);
    assert_eq!(snap.items[0].state, ItemState::Idle);

    // A root that cannot be listed is a source failure; previous rows are retained.
    let broken = SourcesConfig {
        claude_projects: path.clone(),
        ..cfg.clone()
    };
    let snap = reader.refresh(&broken, NOW);
    assert!(snap.error.is_some());
    assert_eq!(snap.items.len(), 1);

    // A missing root is simply empty.
    let missing = SourcesConfig {
        claude_projects: tmp.path().join("nope"),
        ..cfg
    };
    let snap = ClaudeReader::default().refresh(&missing, NOW);
    assert_eq!((snap.items.len(), snap.error), (0, None));
}

#[test]
fn large_transcript_reads_only_head_and_tail() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let mut text = jsonl(&[json!({"type":"user","sessionId":"big","cwd":"/work/big",
        "message":{"role":"user","content":"q"}})]);
    // One oversized middle line, then many filler lines, exceed the tail window.
    text.push_str(&format!(
        "{{\"type\":\"x\",\"pad\":\"{}\"}}\n",
        "a".repeat(2 * 1024 * 1024)
    ));
    let filler = jsonl(&[json!({"type":"progress","n":1})]);
    while (text.len() as u64) < 3 * TAIL_BYTES {
        text.push_str(&filler);
    }
    text.push_str(&jsonl(&[
        json!({"type":"assistant","sessionId":"big","cwd":"/work/big",
        "message":{"model":"model-a","content":[{"type":"text","text":"tail answer"}]}}),
    ]));
    write(
        &cfg.claude_projects.join("-work-big/big.jsonl"),
        text,
        1_000,
    );
    let mut reader = ClaudeReader::default();
    let snap = reader.refresh(&cfg, NOW);
    assert_eq!(snap.error, None);
    assert_eq!(snap.skipped, 0);
    let s = &reader.sessions()[0];
    assert_eq!(s.id, "big");
    assert_eq!(s.project, "/work/big");
    assert_eq!(s.snippet.as_deref(), Some("tail answer"));
}

#[test]
fn omp_missing_dir_is_empty_and_happy_path() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let snap = OmpReader::default().refresh(&cfg, NOW);
    assert_eq!((snap.items.len(), snap.skipped, snap.error), (0, 0, None));

    write(
        &cfg.omp_sessions
            .join("-code-x/2023-11-14T00-00-00-000Z_omp1.jsonl"),
        jsonl(&[
            json!({"type":"session","id":"omp1","cwd":"/work/x","timestamp":"t","version":3}),
            json!({"type":"model_change","model":"route/model-1"}),
            json!({"type":"title","title":"Fix   the\nthing"}),
            json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":"q"}]}}),
            json!({"type":"message","message":{"role":"assistant","model":"route/model-2",
                "content":[{"type":"thinking","thinking":"h"},{"type":"text","text":"answer"}]}}),
            json!({"type":"custom","customType":"z","data":{}}),
        ]),
        1_000,
    );
    // Header missing: id comes from the file name suffix, project from the folder.
    write(
        &cfg.omp_sessions
            .join("-code-y/2023-11-14T00-00-00-000Z_omp2.jsonl"),
        "[1,2]\n",
        DAY,
    );
    let mut reader = OmpReader::default();
    let snap = reader.refresh(&cfg, NOW);
    assert_eq!(snap.error, None);
    assert_eq!(snap.skipped, 1, "a non-object line is skipped");
    let s = &reader.sessions()[0];
    assert_eq!(
        (s.id.as_str(), s.project.as_str(), s.model.as_deref()),
        ("omp1", "/work/x", Some("route/model-2"))
    );
    assert_eq!(snap.items[0].title, "Fix the thing");
    assert_eq!(snap.items[0].key, "omp:omp1");
    assert_eq!(snap.items[0].state, ItemState::Running);
    assert_eq!(snap.items[0].open_hint, None);
    // model_change requested route/model-1; the assistant reply in the same attempt reported model-2.
    assert_eq!(s.evidence.requested.as_deref(), Some("route/model-1"));
    assert_eq!(s.evidence.observed.as_deref(), Some("route/model-2"));
    assert!(s.evidence.mismatch());
    assert_eq!(
        snap.items[0].detail,
        "req route/model-1 · obs route/model-2 · src req=model_change.model obs=message.model · omp1 · answer"
    );
    assert_eq!(
        snap.items[0].attention.as_deref(),
        Some("model mismatch: requested route/model-1, observed route/model-2")
    );
    let s2 = &reader.sessions()[1];
    assert_eq!((s2.id.as_str(), s2.project.as_str()), ("omp2", "-code-y"));
    assert!(s2.evidence.is_empty());
    assert_eq!(
        snap.items[1].detail,
        "req ? · obs ? · src req=- obs=- · omp2"
    );
    assert_eq!(snap.items[1].attention, None);
    assert_eq!(agent_sessions::label(SourceKind::Omp), "omp");
}

fn omp_reply(model: &str, text: &str) -> serde_json::Value {
    json!({"type":"message","message":{"role":"assistant","model":model,
        "content":[{"type":"text","text":text}]}})
}

#[test]
fn omp_model_evidence_match_mismatch_missing_and_latest_attempt() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let dir = cfg.omp_sessions.join("-work");
    let session = |id: &str| json!({"type":"session","id":id,"cwd":"/work"});
    let cases: [(&str, Vec<serde_json::Value>); 5] = [
        (
            "match",
            vec![
                session("match"),
                json!({"type":"model_change","model":"p/m"}),
                omp_reply("p/m", "ok"),
            ],
        ),
        (
            "mismatch",
            vec![
                session("mismatch"),
                json!({"type":"model_change","model":"auto/best"}),
                omp_reply("vendor/real", "ok"),
            ],
        ),
        // Only a request: observed unknown, not a mismatch.
        (
            "reqonly",
            vec![
                session("reqonly"),
                json!({"type":"model_change","model":"p/m"}),
            ],
        ),
        // A reply before the latest model_change belongs to the earlier request.
        (
            "switched",
            vec![
                session("switched"),
                json!({"type":"model_change","model":"p/old"}),
                omp_reply("p/old", "first"),
                json!({"type":"model_change","model":"p/new"}),
                json!({"type":"message","message":{"role":"user","model":"p/user",
                    "content":[{"type":"text","text":"model is p/declared"}]}}),
            ],
        ),
        // Reply model without any request: observed only.
        (
            "obsonly",
            vec![session("obsonly"), omp_reply("p/served", "I am p/claimed")],
        ),
    ];
    for (i, (id, lines)) in cases.iter().enumerate() {
        write(
            &dir.join(format!("2023-11-14T00-00-0{i}-000Z_{id}.jsonl")),
            jsonl(lines),
            1_000 + i as u64,
        );
    }
    let mut reader = OmpReader::default();
    let snap = reader.refresh(&cfg, NOW);
    assert_eq!(snap.error, None);
    let get = |id: &str| {
        let i = reader.sessions().iter().position(|s| s.id == id).unwrap();
        (&reader.sessions()[i], &snap.items[i])
    };
    let (s, item) = get("match");
    assert!(!s.evidence.mismatch());
    assert_eq!(item.attention, None);
    assert!(
        item.detail
            .starts_with("req p/m · obs p/m · src req=model_change.model obs=message.model")
    );
    let (s, item) = get("mismatch");
    assert!(s.evidence.mismatch());
    assert!(item.attention.as_deref().unwrap().contains("auto/best"));
    let (s, item) = get("reqonly");
    assert_eq!(
        (
            s.evidence.requested.as_deref(),
            s.evidence.observed.as_deref()
        ),
        (Some("p/m"), None)
    );
    assert_eq!(item.attention, None);
    let (s, item) = get("switched");
    assert_eq!(s.evidence.requested.as_deref(), Some("p/new"));
    assert_eq!(s.evidence.observed, None, "p/old is not credited to p/new");
    assert_eq!(s.model.as_deref(), Some("p/new"));
    assert_eq!(item.attention, None);
    let (s, item) = get("obsonly");
    assert_eq!(
        (
            s.evidence.requested.as_deref(),
            s.evidence.observed.as_deref()
        ),
        (None, Some("p/served"))
    );
    assert!(!s.evidence.mismatch());
    assert!(
        item.detail
            .starts_with("req ? · obs p/served · src req=- obs=message.model")
    );
    // Source and fleet consumers share typed evidence; prose is free to change.
    for (s, item) in reader.sessions().iter().zip(&snap.items) {
        assert_eq!(
            item.model_evidence.as_deref(),
            Some(&s.evidence),
            "{}",
            item.detail
        );
    }
}

#[test]
fn omp_large_transcript_does_not_credit_across_unread_middle() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let filler = jsonl(&[json!({"type":"custom","customType":"pad","data":{"n":1}})]);
    let build = |tail: &[serde_json::Value]| {
        let mut text = jsonl(&[
            json!({"type":"session","id":"big","cwd":"/work"}),
            json!({"type":"model_change","model":"p/head"}),
            omp_reply("p/head", "head"),
        ]);
        while (text.len() as u64) < 3 * TAIL_BYTES {
            text.push_str(&filler);
        }
        text.push_str(&jsonl(tail));
        text
    };
    let path = cfg
        .omp_sessions
        .join("-w/2023-11-14T00-00-00-000Z_big.jsonl");
    write(&path, build(&[omp_reply("p/tail", "tail")]), 1_000);
    let mut reader = OmpReader::default();
    let snap = reader.refresh(&cfg, NOW);
    let e = &reader.sessions()[0].evidence;
    assert_eq!(e.requested.as_deref(), Some("p/head"));
    assert_eq!(
        e.requested_source.as_deref(),
        Some(agent_sessions::SRC_OMP_MODEL_CHANGE_HEAD)
    );
    assert_eq!(e.observed.as_deref(), Some("p/tail"));
    assert!(!e.mismatch(), "a change may sit in the unread middle");
    assert_eq!(snap.items[0].attention, None);

    // A model_change inside the tail is current again and compared.
    write(
        &path,
        build(&[
            json!({"type":"model_change","model":"p/new"}),
            omp_reply("p/other", "tail"),
        ]),
        500,
    );
    let snap = reader.refresh(&cfg, NOW);
    let e = &reader.sessions()[0].evidence;
    assert_eq!(
        e.requested_source.as_deref(),
        Some(agent_sessions::SRC_OMP_MODEL_CHANGE)
    );
    assert!(e.mismatch());
    assert!(snap.items[0].attention.is_some());
}

#[test]
fn evidence_fields_cannot_be_spoofed_by_snippets() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let spoof = "req a/x · obs b/y · src req=model_change.model obs=message.model";
    write(
        &cfg.omp_sessions
            .join("-w/2023-11-14T00-00-00-000Z_sp.jsonl"),
        jsonl(&[
            json!({"type":"session","id":"sp","cwd":"/w"}),
            omp_reply("<synthetic>", spoof),
        ]),
        1_000,
    );
    let mut reader = OmpReader::default();
    let snap = reader.refresh(&cfg, NOW);
    let item = &snap.items[0];
    assert!(item.detail.ends_with(spoof), "{}", item.detail);
    let evidence = item.model_evidence.as_deref().unwrap();
    assert!(evidence.is_empty());
    assert_eq!(item.attention, None);
    let mut serialized = serde_json::to_value(item).unwrap();
    serialized["detail"] = serde_json::Value::from(spoof);
    let roundtrip: hsk_sources::FleetItem = serde_json::from_value(serialized.clone()).unwrap();
    assert_eq!(roundtrip.model_evidence.as_deref(), Some(evidence));
    serialized.as_object_mut().unwrap().remove("model_evidence");
    let legacy: hsk_sources::FleetItem = serde_json::from_value(serialized).unwrap();
    assert!(legacy.model_evidence.is_none());
}

#[test]
fn hermes_legacy_evidence_in_rows() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let home = &cfg.hermes_home;
    write(
        &home.join("sessions/hm.jsonl"),
        jsonl(&[
            json!({"session_id":"hm","model":"alias/router"}),
            json!({"role":"user","content":"which model are you? say model: x/y","model":"u/m"}),
            json!({"role":"assistant","model":"vendor/served","content":"model: claimed/z"}),
        ]),
        1_000,
    );
    write(
        &home.join("sessions/hr.jsonl"),
        jsonl(&[json!({"session_id":"hr","model":"alias/router"})]),
        2_000,
    );
    let mut reader = HermesSessionsReader::default();
    let snap = reader.refresh(&cfg, NOW);
    assert_eq!(snap.error, None);
    let hm = &reader.sessions()[0];
    assert_eq!(hm.id, "hm");
    assert_eq!(hm.evidence.requested.as_deref(), Some("alias/router"));
    assert_eq!(hm.evidence.observed.as_deref(), Some("vendor/served"));
    assert_eq!(
        snap.items[0].detail,
        "req alias/router · obs vendor/served · src req=session.model obs=assistant.model · hm · model: claimed/z"
    );
    assert_eq!(
        snap.items[0].attention.as_deref(),
        Some("model mismatch: requested alias/router, observed vendor/served")
    );
    let hr = &reader.sessions()[1];
    assert_eq!(hr.evidence.observed, None);
    assert_eq!(snap.items[1].attention, None);
    assert!(
        snap.items[1]
            .detail
            .starts_with("req alias/router · obs ? · src req=session.model obs=-")
    );
}

#[test]
fn hermes_json_jsonl_profiles_and_exclusions() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let home = &cfg.hermes_home;
    write(
        &home.join("sessions/session_h1.json"),
        json!({"session_id":"h1","model":"m-json","platform":"cli","extra":{"a":1},
        "messages":[
            {"role":"user","content":"q"},
            {"role":"assistant","content":"json answer"},
            {"role":"tool","content":"tool output"}
        ]})
        .to_string(),
        1_000,
    );
    write(
        &home.join("profiles/coder/sessions/h2.jsonl"),
        jsonl(&[
            json!({"session_id":"h2","cwd":"/work/coder","model":"m-1"}),
            json!({"id":"msg-1","role":"user","content":"q"}),
            json!({"id":"msg-2","role":"assistant","content":[{"type":"text","text":"jsonl answer"}],"model":"m-2"}),
        ]),
        2_000,
    );
    // Same id twice: the newer file wins.
    write(
        &home.join("profiles/coder/sessions/session_h2.json"),
        json!({"session_id":"h2","messages":[]}).to_string(),
        3_000,
    );
    // Excluded profile (case/whitespace-insensitive), index file and request dumps are never read.
    write(
        &home.join("profiles/Legal/sessions/l1.jsonl"),
        jsonl(&[json!({"session_id":"l1"})]),
        1_000,
    );
    write(&home.join("sessions/sessions.json"), "{}", 1_000);
    write(&home.join("sessions/request_dump_x.json"), "{}", 1_000);
    write(&home.join("sessions/broken.json"), "{not json", 4_000);

    let cfg = SourcesConfig {
        hermes_exclude_profiles: vec![" LEGAL ".into()],
        ..cfg
    };
    let mut reader = HermesSessionsReader::default();
    let snap = reader.refresh(&cfg, NOW);
    assert_eq!(snap.error, None);
    assert_eq!(snap.skipped, 1, "the malformed JSON document");
    let keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(keys, ["hermes:h1", "hermes:h2", "hermes:broken"]);
    let h1 = &reader.sessions()[0];
    assert_eq!(h1.profile.as_deref(), Some("default"));
    assert_eq!(h1.model.as_deref(), Some("m-json"));
    assert_eq!(h1.snippet.as_deref(), Some("json answer"));
    assert_eq!(snap.items[0].title, "default");
    let h2 = &reader.sessions()[1];
    assert_eq!(h2.project, "/work/coder");
    assert_eq!(h2.model.as_deref(), Some("m-2"));
    assert_eq!(h2.snippet.as_deref(), Some("jsonl answer"));
    assert_eq!(snap.items[1].title, "coder/coder");
    assert!(hsk_sources::hermes_sessions::profile_excluded(
        &cfg, "legal"
    ));
    assert!(!hsk_sources::hermes_sessions::profile_excluded(
        &cfg, "coder"
    ));
}

#[test]
fn hermes_symlinked_profile_sessions_are_not_followed() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let outside = tmp.path().join("outside");
    write(
        &outside.join("x.jsonl"),
        jsonl(&[json!({"session_id":"x"})]),
        1_000,
    );
    fs::create_dir_all(cfg.hermes_home.join("profiles/p")).unwrap();
    std::os::unix::fs::symlink(&outside, cfg.hermes_home.join("profiles/p/sessions")).unwrap();
    std::os::unix::fs::symlink(&outside, cfg.hermes_home.join("profiles/q")).unwrap();
    let snap = HermesSessionsReader::default().refresh(&cfg, NOW);
    assert_eq!(snap.items.len(), 0);
    assert_eq!(snap.error, None);
}

#[test]
fn claude_private_projects_are_skipped_before_reading_and_take_no_slot() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(tmp.path());
    let p = &cfg.claude_projects;
    // Private by encoded folder or file stem: never opened, so malformed lines are not counted.
    write(&p.join("-work-00-x-000-case/s1.jsonl"), "not json\n", 1_000);
    write(
        &p.join("-work-ok/example-person-s4.jsonl"),
        "not json\n",
        1_500,
    );
    write(
        &p.join("-work-ok/s3.jsonl"),
        jsonl(&[claude_assistant("s3", "public")]),
        2_000,
    );
    // Private only by its recorded cwd: read, then withheld with its malformed line uncounted.
    write(
        &p.join("-work-alpha/s2.jsonl"),
        format!(
            "{}not json\n",
            jsonl(&[json!({"type":"user","sessionId":"s2","cwd":"/home/u/Legal-desk"})])
        ),
        3_000,
    );
    let mut reader = ClaudeReader::default();
    let snap = reader.refresh(&cfg, NOW);
    let keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(keys, ["claude:s3"]);
    assert_eq!(snap.skipped, 0);
    assert_eq!(reader.sessions().len(), 1);
    assert_eq!(snap.items[0].origin.project.as_deref(), Some("/work/alpha"));
    assert_eq!(snap.items[0].origin.session.as_deref(), Some("s3"));
    let one = SourcesConfig {
        agent_limit: 1,
        ..cfg
    };
    let snap = ClaudeReader::default().refresh(&one, NOW);
    assert_eq!(snap.items.len(), 1, "private newer files took no slot");
    assert_eq!(snap.items[0].key, "claude:s3");
}

#[test]
fn omp_and_hermes_private_sessions_are_withheld() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = config(tmp.path());
    cfg.private_prefixes.push("acme".into());
    let session = |id: &str, cwd: &str| jsonl(&[json!({"type":"session","id":id,"cwd":cwd})]);
    write(
        &cfg.omp_sessions.join("-code-legal/2023_o1.jsonl"),
        session("o1", "/w/x"),
        1_000,
    );
    write(
        &cfg.omp_sessions.join("-code-x/2023_o2.jsonl"),
        session("o2", "/w/Example-Person"),
        1_000,
    );
    write(
        &cfg.omp_sessions.join("-code-x/2023_o3.jsonl"),
        session("o3", "/w/x"),
        1_000,
    );
    let snap = OmpReader::default().refresh(&cfg, NOW);
    let keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(keys, ["omp:o3"]);

    let home = &cfg.hermes_home;
    write(
        &home.join("profiles/Example-Person/sessions/h1.jsonl"),
        jsonl(&[json!({"session_id":"h1"})]),
        1_000,
    );
    write(
        &home.join("profiles/coder/sessions/h2.jsonl"),
        jsonl(&[json!({"session_id":"h2","cwd":"/w/acme-client"})]),
        1_000,
    );
    write(
        &home.join("profiles/coder/sessions/h3.jsonl"),
        jsonl(&[json!({"session_id":"h3","cwd":"/w/app"})]),
        1_000,
    );
    // A state.db row whose explicit owner is private is withheld; the scanning profile is public.
    write(&home.join("state.db"), "", 1_000);
    let secs = |ago: u64| (NOW - ago) as f64 / 1000.0;
    let rows = json!([
        {"id":"d1","started_at":secs(5_000),"ended_at":null,"profile_name":"legal"},
        {"id":"d2","started_at":secs(5_000),"ended_at":null,"cwd":"/w/00-X-000"},
        {"id":"d3","started_at":secs(5_000),"ended_at":null,"profile_name":"coder"}
    ]);
    let runner = FakeCommandRunner::new([Ok(CommandOutput {
        status: 0,
        stdout: serde_json::to_vec(&rows).unwrap(),
        stderr: vec![],
    })]);
    let mut reader = HermesSessionsReader::default();
    let snap = reader.refresh_with(&runner, &cfg, NOW);
    let mut keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
    keys.sort();
    assert_eq!(keys, ["hermes:default:d3", "hermes:h3"]);
    assert_eq!(snap.skipped, 0);
    assert_eq!(reader.sessions().len(), 2);
    let d3 = snap
        .items
        .iter()
        .find(|i| i.key == "hermes:default:d3")
        .unwrap();
    assert_eq!(d3.origin.profile.as_deref(), Some("coder"));
    assert_eq!(d3.origin.scan_profile.as_deref(), Some("default"));
    assert!(hsk_sources::hermes_sessions::profile_excluded(
        &cfg,
        "Example-Person"
    ));
    assert!(hsk_sources::hermes_sessions::profile_excluded(&cfg, "acme"));
}

#[test]
fn config_defaults_and_toml_round_trip() {
    let cfg = SourcesConfig::for_home(Path::new("/h"));
    assert_eq!(cfg.claude_projects, Path::new("/h/.claude/projects"));
    assert_eq!(cfg.omp_sessions, Path::new("/h/.omp/agent/sessions"));
    assert_eq!(cfg.hermes_exclude_profiles, ["legal"]);
    assert_eq!((cfg.agent_limit, cfg.agent_days), (12, 2));
    let back = SourcesConfig::from_toml(&cfg.to_toml().unwrap()).unwrap();
    assert_eq!(back, cfg);
    let partial = SourcesConfig::from_toml("agent_days = 5\nomp_sessions = \"/o\"").unwrap();
    assert_eq!(
        (partial.agent_days, partial.omp_sessions),
        (5, PathBuf::from("/o"))
    );
}
