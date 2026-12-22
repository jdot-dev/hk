//! Hermes sessions: the SQLite session index `<hermes_home>/state.db` (and
//! `<hermes_home>/profiles/<profile>/state.db`), with a fallback to legacy transcripts under
//! `<hermes_home>/sessions` and `<hermes_home>/profiles/<profile>/sessions`, as JSONL or
//! whole-document JSON.
//!
//! Each `state.db` is read through the injected [`CommandRunner`] as
//! `sqlite3 -readonly -json -cmd ".timeout 2000" <db> <SELECT ...>`; this module never opens the
//! database itself and never writes. A profile whose database is missing, is a symlink, or whose
//! query fails is scanned from its legacy transcript directory instead (a failed query counts as
//! one skipped record). Rows are keyed `hermes:<profile>:<id>`; an open session (`ended_at` null)
//! is running, an `end_reason` of `error` is failed, and any other ended session is done.
//!
//! The legacy transcript format is not specified in this repo, so decoding is tolerant: the id is
//! `session_id`, `sessionId` or `id` (else the file stem); `model`, `cwd`/`working_directory`, and
//! `title` are read when present; an assistant message is a record (or `messages[]` element, or a
//! record's `message`) with `role: "assistant"` whose `content` is text or text blocks. Profiles in
//! `hermes_exclude_profiles` or private under [`crate::visibility`] are never listed or opened, and
//! rows whose `profile_name`, `cwd` or id is private are withheld. `sessions.json` (an index) and
//! `request_dump*` files are ignored. Bounds are in [`crate::agent_sessions`].
//!
//! Model evidence ([`agent_sessions::ModelEvidence`]): `state.db` stores only the session's
//! configured `sessions.model`, so a database row has that as the requested model and an unknown
//! observed model. In legacy transcripts the requested model is `model` on a session-shaped record
//! (no `role`, `message` or `content`; `type` absent or `session`/`session_meta`/`meta`) and the
//! observed model is `model` on the latest assistant record or `message`, or on the latest
//! assistant element of `messages[]`. A changed requested model discards an earlier observation.
//! Models on user/tool records and anything inside message text are ignored.
use crate::agent_sessions::{self, Acc, AgentSession, ModelEvidence, ReaderState, Root, Spec};
use crate::{
    CommandRunner, FleetItem, ItemState, RealCommandRunner, SourceError, SourceKind,
    SourceSnapshot, SourcesConfig,
    backend::checked_run,
    util,
    visibility::{Origin, Visibility},
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

fn meta(acc: &mut Acc, v: &Value) {
    acc.set_id(v.get("session_id"));
    acc.set_id(v.get("sessionId"));
    acc.set_cwd(v.get("cwd"));
    acc.set_cwd(v.get("working_directory"));
    acc.set_title(v.get("title"));
}

fn is_assistant(m: &Value) -> bool {
    m.get("role").and_then(Value::as_str) == Some("assistant")
        || m.get("type").and_then(Value::as_str) == Some("assistant")
}

/// A session metadata record: no role, message or content, and no type other than a session one.
/// Only such records supply the requested model.
fn session_shaped(v: &Value) -> bool {
    v.get("role").is_none()
        && v.get("message").is_none()
        && v.get("content").is_none()
        && matches!(
            v.get("type").and_then(Value::as_str),
            None | Some("session" | "session_meta" | "meta")
        )
        && !matches!(v.get("type"), Some(t) if !t.is_string())
}

fn message(acc: &mut Acc, m: &Value, source: &'static str) -> bool {
    let assistant = is_assistant(m);
    if assistant {
        acc.evidence.observe(m.get("model"), source);
        acc.set_snippet(m.get("content"));
    }
    assistant
}

fn line(acc: &mut Acc, v: &Value) {
    meta(acc, v);
    // A bare `id` on a message line is a message id; only trust it on session-shaped records.
    if v.get("role").is_none() && v.get("message").is_none() {
        acc.set_id(v.get("id"));
    }
    if session_shaped(v) {
        acc.evidence
            .request(v.get("model"), agent_sessions::SRC_HERMES_SESSION_RECORD);
    }
    if !message(acc, v, agent_sessions::SRC_HERMES_ASSISTANT)
        && let Some(m) = v.get("message")
    {
        message(acc, m, agent_sessions::SRC_HERMES_MESSAGE);
    }
}

fn document(acc: &mut Acc, v: &Value) {
    let messages = match v {
        Value::Object(_) => {
            meta(acc, v);
            acc.set_id(v.get("id"));
            acc.evidence
                .request(v.get("model"), agent_sessions::SRC_HERMES_SESSION_RECORD);
            v.get("messages").and_then(Value::as_array)
        }
        Value::Array(items) => Some(items),
        _ => None,
    };
    if let Some(messages) = messages {
        // Newest first: the latest assistant model and the latest assistant text are kept.
        for m in messages.iter().rev().filter(|m| is_assistant(m)) {
            if acc.evidence.observed.is_none() {
                acc.evidence
                    .observe(m.get("model"), agent_sessions::SRC_HERMES_DOC_MESSAGE);
            }
            if acc.snippet.is_none() {
                acc.set_snippet(m.get("content"));
            }
            if acc.snippet.is_some() && acc.evidence.observed.is_some() {
                break;
            }
        }
    }
}

fn accept(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    (agent_sessions::has_ext(path, "jsonl") || agent_sessions::has_ext(path, "json"))
        && name != "sessions.json"
        && !name.starts_with("request_dump")
        && !name.starts_with('.')
}

const SPEC: Spec = Spec {
    kind: SourceKind::Hermes,
    accept,
    line,
    document: Some(document),
    // The requested model is session-scoped, so an unread middle does not invalidate it.
    gap: None,
    fallback_id: agent_sessions::stem,
    fallback_project: |_| String::new(),
};

/// True if a profile name is excluded (trimmed, case-insensitive), private under the visibility
/// policy, or is hidden or empty.
pub fn profile_excluded(config: &SourcesConfig, name: &str) -> bool {
    let name = name.trim().to_lowercase();
    name.is_empty() || name.starts_with('.') || !Visibility::new(config).allows_profile(&name)
}

/// Program used to read `state.db`; resolved through `PATH` by the runner.
const SQLITE_PROGRAM: &str = "sqlite3";
/// Columns read from the `sessions` table, in the documented order.
const COLUMNS: &str = "id, source, title, model, cwd, started_at, ended_at, end_reason, \
message_count, last_activity_at, last_activity_description, estimated_cost_usd, profile_name, \
archived, hidden, parent_session_id";
/// Upper bound on profile directories considered per refresh.
const MAX_PROFILES: usize = 256;
/// Upper bound on the bytes of one fleet detail line.
const MAX_DETAIL_BYTES: usize = 240;

/// A non-excluded Hermes profile and the directory holding its `state.db` and `sessions/`.
struct Profile {
    name: String,
    dir: PathBuf,
}

/// The default profile plus every non-excluded, non-symlink profile directory, sorted by name.
fn profiles(config: &SourcesConfig) -> Vec<Profile> {
    let mut out = vec![];
    if !profile_excluded(config, "default") {
        out.push(Profile {
            name: "default".into(),
            dir: config.hermes_home.clone(),
        });
    }
    if let Ok(entries) = fs::read_dir(config.hermes_home.join("profiles")) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .filter(|n| !profile_excluded(config, n))
            .collect();
        names.sort();
        names.truncate(MAX_PROFILES);
        for name in names {
            out.push(Profile {
                dir: config.hermes_home.join("profiles").join(&name),
                name,
            });
        }
    }
    out
}

/// Legacy transcript root for one profile.
fn legacy_root(profile: &Profile) -> Root {
    Root {
        dir: profile.dir.join("sessions"),
        depth: 1,
        profile: Some(profile.name.clone()),
        follow_root: false,
    }
}

/// The profile's `state.db` if it is a regular file (symlinks are not followed).
fn state_db(profile: &Profile) -> Option<PathBuf> {
    let path = profile.dir.join("state.db");
    fs::symlink_metadata(&path)
        .is_ok_and(|m| m.file_type().is_file())
        .then_some(path)
}

/// The read-only `sqlite3` argument vector for one database.
fn sqlite_args(db: &str, limit: usize) -> Vec<String> {
    vec![
        "-readonly".into(),
        "-json".into(),
        "-cmd".into(),
        ".timeout 2000".into(),
        db.into(),
        format!(
            "SELECT {COLUMNS} FROM sessions WHERE archived = 0 AND hidden = 0 \
             ORDER BY COALESCE(last_activity_at, started_at) DESC LIMIT {limit}"
        ),
    ]
}

/// Run the query against one database and return its rows (empty output is zero rows).
fn query(
    runner: &dyn CommandRunner,
    db: &Path,
    config: &SourcesConfig,
) -> Result<Vec<Value>, SourceError> {
    let db = db.to_str().ok_or(SourceError::Decode("state.db path"))?;
    // A leading '-' would be parsed by sqlite3 as an option rather than a file name.
    if db.starts_with('-') {
        return Err(SourceError::Decode("state.db path"));
    }
    let args = sqlite_args(db, config.agent_limit);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let bytes = checked_run(runner, SQLITE_PROGRAM, &argv, config.command_timeout_secs)?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(vec![]);
    }
    util::json_array(&bytes)
}

/// Non-empty trimmed text of a string field.
fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A session id given as text or an integer.
fn id_of(v: &Value) -> Option<String> {
    match v.get("id")? {
        Value::String(s) if !s.trim().is_empty() => Some(agent_sessions::clip_chars(s.trim(), 128)),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Epoch milliseconds from epoch seconds (float or integer, as Hermes stores them), epoch
/// milliseconds (values above 1e12), numeric text, or ISO-8601 text; None if absent or invalid.
fn epoch_ms(v: Option<&Value>) -> Option<u64> {
    let secs_or_ms = |n: f64| -> Option<u64> {
        if !n.is_finite() || n <= 0.0 {
            return None;
        }
        let ms = if n > 1e12 { n } else { n * 1000.0 };
        // `as` saturates on overflow, and the value is finite and positive here.
        Some(ms.min(u64::MAX as f64) as u64)
    };
    match v? {
        Value::Number(n) => n.as_f64().and_then(secs_or_ms),
        Value::String(s) => match s.trim().parse::<f64>() {
            Ok(n) => secs_or_ms(n),
            Err(_) => Some(util::timestamp(&Value::from(s.as_str()))).filter(|&ms| ms > 0),
        },
        _ => None,
    }
}

/// True if a flag column (0/1, boolean or numeric text) is set.
fn flag(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !matches!(s.trim(), "" | "0" | "false"),
        _ => false,
    }
}

/// Map one `sessions` row to a typed session and its fleet row; None if it has no id.
fn from_row(v: &Value, profile: &str, db: &Path) -> Option<(AgentSession, FleetItem)> {
    let id = id_of(v)?;
    let ended = !matches!(v.get("ended_at"), None | Some(Value::Null));
    let failed = text(v, "end_reason").is_some_and(|r| r.eq_ignore_ascii_case("error"));
    let state = match (ended, failed) {
        (false, _) => ItemState::Running,
        (true, true) => ItemState::Failed,
        (true, false) => ItemState::Done,
    };
    let updated_ms = epoch_ms(v.get("last_activity_at"))
        .or_else(|| epoch_ms(v.get("started_at")))
        .unwrap_or(0);
    let title = text(v, "title");
    let model = text(v, "model");
    let cwd = text(v, "cwd");
    let activity = text(v, "last_activity_description");
    let messages = v.get("message_count").and_then(Value::as_u64);
    // `sessions.model` is what the session was configured to request; the table records no
    // provider-reported model, so the observed model stays unknown.
    let mut evidence = ModelEvidence::default();
    evidence.request(v.get("model"), agent_sessions::SRC_HERMES_DB_SESSION);

    let fields = evidence.fields();
    let mut parts = vec![fields.clone()];
    parts.extend(messages.map(|n| format!("{n} msgs")));
    parts.extend(cwd.clone());
    parts.extend(activity.clone());

    let key = format!(
        "{}:{profile}:{id}",
        agent_sessions::label(SourceKind::Hermes)
    );
    let mut item = util::row(
        key,
        SourceKind::Hermes,
        title.clone().unwrap_or_else(|| id.clone()),
    );
    item.state = state;
    item.updated_ms = updated_ms;
    item.model_evidence = Some(Box::new(evidence.clone()));
    item.detail = util::clip(
        util::line(&parts.join(" · ")),
        MAX_DETAIL_BYTES.max(fields.len()),
    );
    item.attention = evidence.attention();
    // `profile_name` is explicit ownership; the profile whose state.db held the row is only
    // where it was found.
    item.origin = Origin {
        profile: text(v, "profile_name"),
        scan_profile: Some(profile.to_owned()),
        project: cwd.clone(),
        session: Some(id.clone()),
        ..Default::default()
    };
    item.parent = text(v, "parent_session_id").map(|p| {
        format!(
            "{}:{profile}:{}",
            agent_sessions::label(SourceKind::Hermes),
            agent_sessions::clip_chars(&p, 128)
        )
    });
    let session = AgentSession {
        source: SourceKind::Hermes,
        id,
        project: cwd.unwrap_or_default(),
        profile: Some(profile.to_owned()),
        model,
        evidence,
        title,
        snippet: activity,
        updated_ms,
        live: state == ItemState::Running,
        path: db.to_path_buf(),
    };
    Some((session, item))
}

/// Cached recent Hermes sessions across non-excluded profiles.
#[derive(Debug, Default)]
pub struct HermesSessionsReader {
    legacy: ReaderState,
    snapshot: SourceSnapshot,
    sessions: Vec<AgentSession>,
}
impl HermesSessionsReader {
    /// Cached fleet rows (source label "hermes").
    pub fn items(&self) -> &[FleetItem] {
        &self.snapshot.items
    }
    /// Cached typed session summaries, newest first.
    pub fn sessions(&self) -> &[AgentSession] {
        &self.sessions
    }
    /// Refresh using the real `sqlite3` binary for any `state.db` present; see [`Self::refresh_with`].
    pub fn refresh(&mut self, config: &SourcesConfig, now: u64) -> SourceSnapshot {
        self.refresh_with(&RealCommandRunner, config, now)
    }
    /// Read the newest `agent_limit` sessions active within `agent_days` from each profile's
    /// `state.db` through `runner`, scanning legacy transcripts for profiles without one.
    pub fn refresh_with(
        &mut self,
        runner: &dyn CommandRunner,
        config: &SourcesConfig,
        now: u64,
    ) -> SourceSnapshot {
        let min_ms = now.saturating_sub(u64::from(config.agent_days).saturating_mul(86_400_000));
        let enabled = config.agent_days > 0 && config.agent_limit > 0;
        let visibility = Visibility::new(config);
        let mut rows: Vec<(AgentSession, FleetItem)> = vec![];
        let mut legacy_roots = vec![];
        let mut skipped = 0u32;
        for profile in profiles(config) {
            let Some(db) = state_db(&profile).filter(|_| enabled) else {
                legacy_roots.push(legacy_root(&profile));
                continue;
            };
            match query(runner, &db, config) {
                Ok(values) => {
                    for v in &values {
                        if flag(v, "archived") || flag(v, "hidden") {
                            continue;
                        }
                        match from_row(v, &profile.name, &db) {
                            // Private rows are dropped uncounted.
                            Some(row) if !visibility.allows_item(&row.1) => {}
                            Some(row) if row.0.updated_ms >= min_ms => rows.push(row),
                            Some(_) => {}
                            None => skipped = skipped.saturating_add(1),
                        }
                    }
                }
                Err(_) => {
                    skipped = skipped.saturating_add(1);
                    legacy_roots.push(legacy_root(&profile));
                }
            }
        }
        let legacy = self.legacy.refresh(&SPEC, &legacy_roots, config, now);
        let from_db = !rows.is_empty();
        rows.extend(
            self.legacy
                .sessions
                .iter()
                .cloned()
                .zip(legacy.items.iter().cloned()),
        );
        if from_db {
            // Stable, so legacy rows keep their scanner order among equal timestamps.
            rows.sort_by_key(|a| std::cmp::Reverse(a.0.updated_ms));
            rows.truncate(config.agent_limit);
        }
        let (sessions, items) = rows.into_iter().unzip();
        self.sessions = sessions;
        self.snapshot = SourceSnapshot {
            items,
            skipped: skipped.saturating_add(legacy.skipped),
            error: legacy.error,
            fetched_ms: now,
        };
        self.snapshot.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommandOutput, FakeCommandRunner};
    use serde_json::json;
    use tempfile::TempDir;

    const NOW: u64 = 1_800_000_000_000;

    fn config(home: &Path) -> SourcesConfig {
        SourcesConfig {
            hermes_home: home.to_path_buf(),
            hermes_exclude_profiles: vec!["legal".into()],
            agent_limit: 10,
            agent_days: 2,
            ..SourcesConfig::for_home(home)
        }
    }

    fn touch(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn ok(rows: Value) -> Result<CommandOutput, SourceError> {
        Ok(CommandOutput {
            status: 0,
            stdout: serde_json::to_vec(&rows).unwrap(),
            stderr: vec![],
        })
    }

    fn secs(ms: u64) -> f64 {
        ms as f64 / 1000.0
    }

    #[test]
    fn sqlite_rows_become_fleet_items() {
        let tmp = TempDir::new().unwrap();
        let cfg = config(tmp.path());
        touch(&tmp.path().join("state.db"), "");
        // A legacy transcript that must be ignored because state.db answered.
        touch(
            &tmp.path().join("sessions/old.jsonl"),
            "{\"session_id\":\"old\"}\n",
        );
        let runner = FakeCommandRunner::new([ok(json!([
            {"id":"s-run","source":"cli","title":"Fix build","model":"m-1","cwd":"/work/a",
             "started_at":secs(NOW - 60_000),"ended_at":null,"end_reason":null,"message_count":7,
             "last_activity_at":secs(NOW - 1_000),"last_activity_description":"running tests",
             "estimated_cost_usd":0.12,"profile_name":null,"archived":0,"hidden":0,
             "parent_session_id":null},
            {"id":"s-done","source":"cli","title":null,"model":"m-2","cwd":null,
             "started_at":secs(NOW - 120_000),"ended_at":secs(NOW - 100_000),
             "end_reason":"completed","message_count":3,"last_activity_at":null,
             "last_activity_description":null,"estimated_cost_usd":null,"profile_name":null,
             "archived":0,"hidden":0,"parent_session_id":"s-run"},
            {"id":"s-err","title":"Broke","started_at":secs(NOW - 200_000),
             "ended_at":secs(NOW - 150_000),"end_reason":"error","archived":0,"hidden":0},
            {"id":"s-ancient","started_at":secs(NOW - 30 * 86_400_000),"ended_at":null,
             "archived":0,"hidden":0},
            {"title":"no id","archived":0,"hidden":0}
        ]))]);
        let mut reader = HermesSessionsReader::default();
        let snap = reader.refresh_with(&runner, &cfg, NOW);
        assert_eq!(snap.error, None);
        assert_eq!(snap.skipped, 1, "the row without an id");
        let keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "hermes:default:s-run",
                "hermes:default:s-done",
                "hermes:default:s-err"
            ]
        );
        let run = &snap.items[0];
        assert_eq!(run.source, SourceKind::Hermes);
        assert_eq!(run.title, "Fix build");
        assert_eq!(run.state, ItemState::Running);
        assert_eq!(run.updated_ms, NOW - 1_000);
        assert_eq!(
            run.detail,
            "req m-1 · obs ? · src req=state.db:sessions.model obs=- · 7 msgs · /work/a · running tests"
        );
        assert_eq!(run.attention, None, "observed is unknown, so no mismatch");
        let done = &snap.items[1];
        assert_eq!(done.title, "s-done");
        assert_eq!(done.state, ItemState::Done);
        assert_eq!(done.updated_ms, NOW - 120_000, "falls back to started_at");
        assert_eq!(
            done.detail,
            "req m-2 · obs ? · src req=state.db:sessions.model obs=- · 3 msgs"
        );
        assert_eq!(
            snap.items[2].detail, "req ? · obs ? · src req=- obs=-",
            "no model column: both unknown"
        );
        assert_eq!(done.parent.as_deref(), Some("hermes:default:s-run"));
        assert_eq!(snap.items[2].state, ItemState::Failed);

        let s = &reader.sessions()[0];
        assert_eq!(s.id, "s-run");
        assert_eq!(s.profile.as_deref(), Some("default"));
        assert_eq!(s.project, "/work/a");
        assert!(s.live);
        assert_eq!(s.model.as_deref(), Some("m-1"));
        assert_eq!(s.evidence.requested.as_deref(), Some("m-1"));
        assert_eq!(
            s.evidence.requested_source.as_deref(),
            Some(agent_sessions::SRC_HERMES_DB_SESSION)
        );
        assert_eq!(
            (&s.evidence.observed, s.evidence.observed_source.as_deref()),
            (&None, None)
        );
        assert!(!s.evidence.mismatch());
        assert_eq!(s.path, tmp.path().join("state.db"));
        assert_eq!(reader.items(), &snap.items[..]);

        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, "sqlite3");
        let db = tmp.path().join("state.db").to_str().unwrap().to_owned();
        assert_eq!(
            calls[0].args[..5],
            ["-readonly", "-json", "-cmd", ".timeout 2000", db.as_str()]
        );
        assert!(calls[0].args[5].starts_with(&format!("SELECT {COLUMNS} FROM sessions")));
        assert!(
            calls[0].args[5]
                .ends_with("WHERE archived = 0 AND hidden = 0 ORDER BY COALESCE(last_activity_at, started_at) DESC LIMIT 10")
        );
    }

    #[test]
    fn excluded_and_hidden_profiles_are_never_queried() {
        let tmp = TempDir::new().unwrap();
        let cfg = SourcesConfig {
            hermes_exclude_profiles: vec![" LEGAL ".into()],
            ..config(tmp.path())
        };
        for p in ["coder", "legal", ".hidden"] {
            touch(&tmp.path().join("profiles").join(p).join("state.db"), "");
        }
        let runner = FakeCommandRunner::new([ok(json!([
            {"id":"c1","started_at":secs(NOW - 5_000),"ended_at":null,"archived":0,"hidden":0},
            {"id":"c2","started_at":secs(NOW - 4_000),"ended_at":null,"archived":1,"hidden":0}
        ]))]);
        let snap = HermesSessionsReader::default().refresh_with(&runner, &cfg, NOW);
        assert_eq!(snap.error, None);
        let keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["hermes:coder:c1"]);
        let calls = runner.calls();
        assert_eq!(calls.len(), 1, "only the coder profile database is queried");
        let db = tmp.path().join("profiles/coder/state.db");
        assert_eq!(calls[0].args[4], db.to_str().unwrap());
    }

    #[test]
    fn missing_state_db_uses_legacy_transcripts() {
        let tmp = TempDir::new().unwrap();
        let cfg = config(tmp.path());
        touch(
            &tmp.path().join("sessions/h1.jsonl"),
            "{\"session_id\":\"h1\",\"model\":\"m-legacy\"}\n",
        );
        let runner = FakeCommandRunner::new([]);
        let mut reader = HermesSessionsReader::default();
        // The legacy scanner compares file mtimes with `now`; use the real clock here.
        let now = util::modified(&tmp.path().join("sessions/h1.jsonl")) + 1_000;
        let snap = reader.refresh_with(&runner, &cfg, now);
        assert_eq!(snap.error, None);
        let keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["hermes:h1"]);
        assert_eq!(reader.sessions()[0].model.as_deref(), Some("m-legacy"));
        assert!(runner.calls().is_empty(), "no sqlite3 without a state.db");
    }

    #[test]
    fn failed_query_falls_back_to_legacy_for_that_profile() {
        let tmp = TempDir::new().unwrap();
        let cfg = config(tmp.path());
        touch(&tmp.path().join("state.db"), "");
        touch(
            &tmp.path().join("sessions/h1.jsonl"),
            "{\"session_id\":\"h1\"}\n",
        );
        touch(&tmp.path().join("profiles/coder/state.db"), "");
        let runner = FakeCommandRunner::new([
            Ok(CommandOutput {
                status: 1,
                stdout: vec![],
                stderr: b"Error: no such table: sessions".to_vec(),
            }),
            ok(json!([{"id":"c1","started_at":"bad","ended_at":null}])),
        ]);
        let now = util::modified(&tmp.path().join("sessions/h1.jsonl")) + 1_000;
        let snap = HermesSessionsReader::default().refresh_with(&runner, &cfg, now);
        assert_eq!(snap.error, None);
        assert_eq!(snap.skipped, 1, "the failed default query");
        let mut keys: Vec<_> = snap.items.iter().map(|i| i.key.as_str()).collect();
        keys.sort();
        // c1 has no usable timestamp, so it falls outside the activity window.
        assert_eq!(keys, ["hermes:h1"]);
        assert_eq!(runner.calls().len(), 2);
    }

    #[test]
    fn empty_sqlite_output_is_zero_rows() {
        let tmp = TempDir::new().unwrap();
        touch(&tmp.path().join("state.db"), "");
        let runner = FakeCommandRunner::new([Ok(CommandOutput {
            status: 0,
            stdout: b"\n".to_vec(),
            stderr: vec![],
        })]);
        let snap = HermesSessionsReader::default().refresh_with(&runner, &config(tmp.path()), NOW);
        assert_eq!((snap.items.len(), snap.skipped, snap.error), (0, 0, None));
    }

    fn lines(records: &[Value]) -> agent_sessions::ModelEvidence {
        let mut acc = Acc::default();
        for r in records {
            line(&mut acc, r);
        }
        acc.evidence
    }

    #[test]
    fn legacy_requested_versus_observed() {
        use crate::agent_sessions::{
            SRC_HERMES_ASSISTANT, SRC_HERMES_MESSAGE, SRC_HERMES_SESSION_RECORD,
        };
        // Match.
        let e = lines(&[
            json!({"session_id":"s","model":"m-1"}),
            json!({"role":"assistant","model":"m-1","content":"ok"}),
        ]);
        assert_eq!(
            e.requested_source.as_deref(),
            Some(SRC_HERMES_SESSION_RECORD)
        );
        assert_eq!(e.observed_source.as_deref(), Some(SRC_HERMES_ASSISTANT));
        assert!(!e.mismatch());
        // Mismatch (case-insensitive comparison).
        let e = lines(&[
            json!({"session_id":"s","model":"Router/Alias"}),
            json!({"message":{"role":"assistant","model":"vendor/served","content":"x"}}),
        ]);
        assert_eq!(e.observed_source.as_deref(), Some(SRC_HERMES_MESSAGE));
        assert!(e.mismatch());
        assert!(
            !lines(&[
                json!({"session_id":"s","model":"A/B"}),
                json!({"role":"assistant","model":"a/b"}),
            ])
            .mismatch()
        );
        // Only a request recorded: observed unknown, no mismatch.
        let e = lines(&[json!({"session_id":"s","model":"m-1"})]);
        assert_eq!((e.observed.as_deref(), e.mismatch()), (None, false));
        // A changed session model discards the earlier observation.
        let e = lines(&[
            json!({"session_id":"s","model":"m-1"}),
            json!({"role":"assistant","model":"m-1"}),
            json!({"type":"session_meta","model":"m-2"}),
        ]);
        assert_eq!(e.requested.as_deref(), Some("m-2"));
        assert_eq!(e.observed, None);
    }

    #[test]
    fn legacy_misleading_fields_are_not_evidence() {
        let e = lines(&[
            // A model on a user/tool record, or declared in text, is neither requested nor observed.
            json!({"role":"user","model":"u/model","content":"use model x/declared"}),
            json!({"role":"tool","model":"t/model","content":"{\"model\":\"y/tool\"}"}),
            json!({"type":"user","model":"typed/user"}),
            json!({"type":"tool_result","model":"typed/tool"}),
            json!({"content":"model: z/bare","model":"bare/content"}),
            json!({"role":"assistant","content":"I am model q/claimed"}),
            json!({"role":"assistant","model":"<synthetic>","content":"x"}),
            json!({"role":"assistant","model":"?","content":"x"}),
        ]);
        assert!(e.is_empty(), "{e:?}");
        // An assistant record's own `model` is observed only, never also the request.
        let e = lines(&[json!({"role":"assistant","model":"m-o","session_id":"s"})]);
        assert_eq!((e.requested, e.observed.as_deref()), (None, Some("m-o")));
    }

    #[test]
    fn document_uses_latest_assistant_model() {
        let mut acc = Acc::default();
        document(
            &mut acc,
            &json!({"session_id":"d","model":"req/m","messages":[
                {"role":"assistant","model":"old/served","content":"first"},
                {"role":"user","model":"user/m","content":"q"},
                {"role":"assistant","model":"new/served","content":[{"type":"tool_use"}]},
                {"role":"assistant","content":"last text"},
                {"role":"tool","content":"tool output"}
            ]}),
        );
        let e = &acc.evidence;
        assert_eq!(e.requested.as_deref(), Some("req/m"));
        assert_eq!(e.observed.as_deref(), Some("new/served"));
        assert_eq!(
            e.observed_source.as_deref(),
            Some(agent_sessions::SRC_HERMES_DOC_MESSAGE)
        );
        assert!(e.mismatch());
        assert_eq!(acc.snippet.as_deref(), Some("last text"));
    }

    #[test]
    fn db_misleading_columns_and_long_models() {
        let row = json!({"id":"x","started_at":secs(NOW),"ended_at":null,
            "model":"m·1","title":"model: t/title","last_activity_description":
            "req evil · obs evil · src req=session.model obs=message.model","cwd":"/w"});
        let (s, item) = from_row(&row, "default", Path::new("/db")).unwrap();
        assert_eq!(
            s.evidence.requested.as_deref(),
            Some("m.1"),
            "separator replaced"
        );
        assert_eq!(s.evidence.observed, None);
        let parsed = item.model_evidence.as_deref().unwrap();
        assert_eq!(
            parsed, &s.evidence,
            "free text cannot override the leading fields"
        );
        // Long multi-byte model names never push the evidence fields past the clip.
        let long = "模".repeat(200);
        let row = json!({"id":"y","started_at":secs(NOW),"model":long,
            "last_activity_description":"z".repeat(500)});
        let (s, item) = from_row(&row, "default", Path::new("/db")).unwrap();
        assert_eq!(item.model_evidence.as_deref(), Some(&s.evidence));
    }

    #[test]
    fn epoch_ms_accepts_seconds_millis_and_text() {
        assert_eq!(
            epoch_ms(Some(&json!(1_700_000_000.5))),
            Some(1_700_000_000_500)
        );
        assert_eq!(
            epoch_ms(Some(&json!(1_700_000_000_000u64))),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            epoch_ms(Some(&json!("1700000000"))),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            epoch_ms(Some(&json!("2023-11-14T22:13:20Z"))),
            Some(1_700_000_000_000)
        );
        assert_eq!(epoch_ms(Some(&Value::Null)), None);
        assert_eq!(epoch_ms(Some(&json!(-1))), None);
        assert_eq!(epoch_ms(None), None);
    }
}
