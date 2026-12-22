//! Slow, explicitly refreshed kanban source with per-board stale caches.
//!
//! Each board is read from `<hermes_home>/kanban/boards/<board>/kanban.db` with the read-only
//! `sqlite3` CLI when that file exists (milliseconds), falling back to `hermes kanban --board <b>
//! list --json` (about a second of Python startup) when it is absent or the query fails.
use crate::{
    CommandRunner, FleetItem, ItemState, SourceError, SourceKind, SourceSnapshot, SourcesConfig,
    backend::checked_run,
    util,
    visibility::{Origin, Visibility, nonempty},
};
use hsk_hermes::kanban::{CardStatus, parse_list};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Kanban reader intended for a slow background polling thread.
#[derive(Debug, Default)]
pub struct KanbanReader {
    boards: BTreeMap<String, Vec<FleetItem>>,
    snapshot: SourceSnapshot,
}
impl KanbanReader {
    /// Cached cards without I/O.
    pub fn items(&self) -> &[FleetItem] {
        &self.snapshot.items
    }
    /// Query included boards only; a failing board retains its last good cards.
    pub fn refresh(
        &mut self,
        runner: &dyn CommandRunner,
        config: &SourcesConfig,
        now: u64,
    ) -> SourceSnapshot {
        let visibility = Visibility::new(config);
        self.boards.retain(|b, _| {
            excluded(b, &config.boards)
                && valid_board(b)
                && !excluded(b, &config.exclude_boards)
                && visibility.allows_board(b)
        });
        let mut snapshot = SourceSnapshot {
            fetched_ms: now,
            ..Default::default()
        };
        let mut queried = std::collections::BTreeSet::new();
        for board in &config.boards {
            let private = visibility.is_private(board);
            if !valid_board(board) {
                // A private board's name never appears in an error.
                snapshot.error = Some(if private {
                    "invalid board name: no surrounding whitespace, empty name or leading '-'"
                        .into()
                } else {
                    format!(
                        "invalid board name {board:?}: no surrounding whitespace, empty name or leading '-'"
                    )
                });
                continue;
            }
            // Private boards are never queried, like explicitly excluded ones.
            if private
                || excluded(board, &config.exclude_boards)
                || !queried.insert(board.to_lowercase())
            {
                continue;
            }
            let values = match fetch_board(runner, config, board) {
                Ok(v) => v,
                Err(e) => {
                    snapshot.error = Some(e.to_string());
                    continue;
                }
            };
            let items = cards(board, values, &mut snapshot.skipped, &visibility);
            self.boards.insert(board.clone(), items);
        }
        for rows in self.boards.values_mut() {
            visibility.retain(rows);
        }
        snapshot.items = self.boards.values().flatten().cloned().collect();
        self.snapshot = snapshot;
        self.snapshot.clone()
    }
}

/// SQLite command-line program used for the read-only board fastpath.
pub const SQLITE_PROGRAM: &str = "sqlite3";
/// Columns read from a board's `tasks` table, newest first; mirrors `hermes kanban list --json`.
pub const TASKS_QUERY: &str = "SELECT id, title, body, assignee, status, priority, created_by, \
created_at, started_at, completed_at, workspace_kind, workspace_path, branch_name, project_id, \
claim_lock, claim_expires, tenant, result, idempotency_key, consecutive_failures, worker_pid, \
worker_started_at, last_failure_error, max_runtime_seconds, last_heartbeat_at, current_run_id, \
workflow_template_id, current_step_key, skills, model_override, provider_override, \
reasoning_effort, max_retries, goal_mode, goal_max_turns, session_id, block_kind, \
block_recurrences, completion_contract FROM tasks ORDER BY created_at DESC";

/// Path of a board's database, or `None` when the name cannot be a single path component.
pub fn board_db_path(hermes_home: &Path, board: &str) -> Option<PathBuf> {
    let unsafe_name =
        board == "." || board == ".." || board.contains(['/', '\\', '\0']) || !valid_board(board);
    (!unsafe_name).then(|| {
        hermes_home
            .join("kanban")
            .join("boards")
            .join(board)
            .join("kanban.db")
    })
}

/// Raw card objects for one board: the read-only SQLite fastpath when the board database exists
/// and answers with a JSON array, otherwise `hermes kanban --board <board> list --json`.
fn fetch_board(
    runner: &dyn CommandRunner,
    config: &SourcesConfig,
    board: &str,
) -> Result<Vec<Value>, SourceError> {
    if let Some(values) = board_db_path(&config.hermes_home, board)
        .filter(|p| p.is_file())
        .and_then(|p| sqlite_rows(runner, &p, config.kanban_timeout_secs))
    {
        return Ok(values);
    }
    let args = ["kanban", "--board", board, "list", "--json"];
    let bytes = checked_run(
        runner,
        &config.hermes_program,
        &args,
        config.kanban_timeout_secs,
    )?;
    // Recover valid cards around noise; malformed elements are skipped later.
    util::json_array(&bytes)
}

/// Query the board database; `None` on any failure so the caller falls back to the Hermes CLI.
fn sqlite_rows(runner: &dyn CommandRunner, db: &Path, seconds: u64) -> Option<Vec<Value>> {
    let db = db.to_str()?;
    let args = [
        "-readonly",
        "-json",
        "-cmd",
        ".timeout 2000",
        db,
        TASKS_QUERY,
    ];
    let bytes = checked_run(runner, SQLITE_PROGRAM, &args, seconds).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    // `sqlite3 -json` prints nothing at all for an empty result set.
    if text.trim().is_empty() {
        return Some(vec![]);
    }
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(text) else {
        return None;
    };
    Some(rows.into_iter().map(normalize_row).collect())
}

/// Coerce SQLite storage types to the shapes the Hermes CLI prints: integer ids become strings
/// and JSON-encoded `skills` text becomes an array.
fn normalize_row(mut row: Value) -> Value {
    if let Some(obj) = row.as_object_mut() {
        if let Some(id) = obj.get_mut("id")
            && let Value::Number(n) = id
        {
            *id = Value::String(n.to_string());
        }
        if let Some(skills) = obj.get_mut("skills")
            && let Some(parsed) = skills
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .filter(Value::is_array)
        {
            *skills = parsed;
        }
    }
    row
}

/// Map raw card objects to fleet rows using the Hermes parser for every accepted object, so field
/// coercion and status mapping are identical whichever backend produced them. Cards whose
/// structured origin is private are dropped without being counted.
fn cards(
    board: &str,
    values: Vec<Value>,
    skipped: &mut u32,
    visibility: &Visibility,
) -> Vec<FleetItem> {
    let mut items = vec![];
    for value in values {
        let encoded = format!("[{value}]");
        let Ok(mut cards) = parse_list(&encoded) else {
            *skipped += 1;
            continue;
        };
        let Some(card) = cards.pop() else {
            *skipped += 1;
            continue;
        };
        let Some(id) = card.id.filter(|s| !s.is_empty()) else {
            *skipped += 1;
            continue;
        };
        let text = |v: &Option<String>| v.as_deref().and_then(nonempty);
        let origin = Origin {
            profile: text(&card.assignee),
            owner: text(&card.tenant).or_else(|| text(&card.created_by)),
            board: nonempty(board),
            project: text(&card.project_id),
            workspace: text(&card.workspace_path),
            session: text(&card.session_id),
            ..Default::default()
        };
        let mut item = util::row(
            format!("kanban:{board}:{id}"),
            SourceKind::Kanban,
            card.title.unwrap_or_else(|| id.clone()),
        );
        item.origin = origin;
        if !visibility.allows_item(&item) {
            continue;
        }
        item.state = match card.status {
            Some(CardStatus::Running) => ItemState::Running,
            Some(CardStatus::Blocked) if value["block_kind"].as_str() == Some("needs_input") => {
                ItemState::NeedsYou
            }
            Some(CardStatus::Blocked) => ItemState::Blocked,
            Some(CardStatus::Review) => ItemState::NeedsYou,
            Some(CardStatus::Done | CardStatus::Archived) => ItemState::Done,
            Some(
                CardStatus::Triage
                | CardStatus::Backlog
                | CardStatus::Todo
                | CardStatus::Scheduled
                | CardStatus::Ready,
            ) => ItemState::Waiting,
            _ => ItemState::Unknown,
        };
        item.updated_ms = card
            .completed_at
            .or(card.started_at)
            .or(card.created_at)
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or(0)
            .saturating_mul(1000);
        item.detail = util::line(&format!(
            "{board} {} {}",
            card.assignee.unwrap_or_default(),
            card.model_override.unwrap_or_default()
        ));
        if matches!(item.state, ItemState::Blocked | ItemState::NeedsYou) {
            item.attention = Some(util::line(&card.last_failure_error.unwrap_or_else(|| {
                if item.state == ItemState::Blocked {
                    "blocked".into()
                } else {
                    "review required".into()
                }
            })));
        }
        items.push(item);
    }
    items
}

/// Compare board exclusions after trimming and case folding both sides.
pub fn excluded(board: &str, exclusions: &[String]) -> bool {
    exclusions
        .iter()
        .any(|b| b.trim().to_lowercase() == board.trim().to_lowercase())
}
/// Board arguments must be nonempty, trimmed and cannot be options.
pub fn valid_board(board: &str) -> bool {
    !board.is_empty() && board == board.trim() && !board.starts_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommandOutput, FakeCommandRunner};
    use serde_json::json;
    use tempfile::TempDir;

    fn ok(stdout: impl Into<Vec<u8>>) -> Result<CommandOutput, SourceError> {
        Ok(CommandOutput {
            status: 0,
            stdout: stdout.into(),
            ..Default::default()
        })
    }
    fn failed() -> Result<CommandOutput, SourceError> {
        Ok(CommandOutput {
            status: 1,
            stderr: b"Error: no such table: tasks".to_vec(),
            ..Default::default()
        })
    }
    /// Temp Hermes home; `with_db` creates an (empty) `kanban.db` for each board.
    fn home(boards: &[&str], with_db: bool) -> (TempDir, SourcesConfig) {
        let tmp = TempDir::new().unwrap();
        if with_db {
            for b in boards {
                let path = board_db_path(tmp.path(), b).unwrap();
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, b"").unwrap();
            }
        }
        let config = SourcesConfig {
            hermes_home: tmp.path().into(),
            hermes_program: "hermes-fake".into(),
            boards: boards.iter().map(|b| (*b).into()).collect(),
            ..Default::default()
        };
        (tmp, config)
    }
    /// Synthetic rows shaped like `sqlite3 -json` output of the tasks query.
    fn sqlite_rows_json() -> Vec<u8> {
        serde_json::to_vec(&json!([
            {"id": "t1", "title": "run", "status": "running", "assignee": "w", "created_at": 5,
             "started_at": 7, "completed_at": null, "skills": "[\"a\",\"b\"]",
             "model_override": "m", "priority": 0, "goal_mode": 0},
            {"id": 42, "title": null, "status": "blocked", "last_failure_error": "boom",
             "created_at": 3},
            {"id": "t3", "status": "review", "created_at": 2},
            {"id": "t4", "status": "done", "completed_at": 9, "skills": "not json"},
            {"id": "", "status": "todo"},
            {"id": "t6", "status": "archived"},
            {"id": "t7", "status": "triage"},
            {"id": "t8", "status": "something-new"}
        ]))
        .unwrap()
    }

    #[test]
    fn only_an_explicit_input_block_requests_human_attention() {
        let rows = cards(
            "public",
            vec![
                serde_json::json!({"id":"decision","status":"blocked","block_kind":"needs_input"}),
                serde_json::json!({"id":"dependency","status":"blocked","block_kind":"dependency"}),
                serde_json::json!({"id":"free-text","status":"blocked","title":"needs_input"}),
            ],
            &mut 0,
            &Visibility::default(),
        );
        assert_eq!(
            rows.iter().map(|r| r.state).collect::<Vec<_>>(),
            [ItemState::NeedsYou, ItemState::Blocked, ItemState::Blocked]
        );
    }

    #[test]
    fn sqlite_fastpath_used_when_db_exists() {
        let (tmp, config) = home(&["main"], true);
        let runner = FakeCommandRunner::new([ok(sqlite_rows_json())]);
        let s = KanbanReader::default().refresh(&runner, &config, 0);
        let calls = runner.calls();
        assert_eq!(calls.len(), 1, "hermes CLI must not be called");
        assert_eq!(calls[0].program, SQLITE_PROGRAM);
        let db = board_db_path(tmp.path(), "main").unwrap();
        assert_eq!(
            calls[0].args,
            [
                "-readonly",
                "-json",
                "-cmd",
                ".timeout 2000",
                db.to_str().unwrap(),
                TASKS_QUERY
            ]
        );
        assert_eq!(calls[0].timeout.as_secs(), config.kanban_timeout_secs);
        assert!(s.error.is_none());
        assert_eq!(s.skipped, 1, "empty id is skipped");
        let ids: Vec<_> = s.items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            ids,
            [
                "kanban:main:t1",
                "kanban:main:42",
                "kanban:main:t3",
                "kanban:main:t4",
                "kanban:main:t6",
                "kanban:main:t7",
                "kanban:main:t8"
            ]
        );
        let states: Vec<_> = s.items.iter().map(|i| i.state).collect();
        assert_eq!(
            states,
            [
                ItemState::Running,
                ItemState::Blocked,
                ItemState::NeedsYou,
                ItemState::Done,
                ItemState::Done,
                ItemState::Waiting,
                ItemState::Unknown
            ]
        );
        assert_eq!(s.items[0].updated_ms, 7000);
        assert_eq!(s.items[1].title, "42");
        assert_eq!(s.items[1].attention.as_deref(), Some("boom"));
        assert_eq!(s.items[2].attention.as_deref(), Some("review required"));
        assert!(s.items[3].attention.is_none());
    }

    #[test]
    fn sqlite_and_cli_backends_produce_identical_items() {
        let cli_cards = json!([
            {"id": "t1", "title": "run", "status": "running", "assignee": "w", "created_at": 5,
             "started_at": 7, "skills": ["a", "b"], "model_override": "m"},
            {"id": "42", "status": "blocked", "last_failure_error": "boom", "created_at": 3},
            {"id": "t3", "status": "review", "created_at": 2},
            {"id": "t4", "status": "done", "completed_at": 9},
            {"id": "", "status": "todo"},
            {"id": "t6", "status": "archived"},
            {"id": "t7", "status": "triage"},
            {"id": "t8", "status": "something-new"}
        ]);
        let (_a, sqlite_cfg) = home(&["main"], true);
        let fast = FakeCommandRunner::new([ok(sqlite_rows_json())]);
        let fast = KanbanReader::default().refresh(&fast, &sqlite_cfg, 0);
        let (_b, cli_cfg) = home(&["main"], false);
        let slow = FakeCommandRunner::new([ok(serde_json::to_vec(&cli_cards).unwrap())]);
        let slow_snapshot = KanbanReader::default().refresh(&slow, &cli_cfg, 0);
        assert_eq!(slow.calls()[0].program, "hermes-fake");
        assert_eq!(fast.items, slow_snapshot.items);
        assert_eq!(fast.skipped, slow_snapshot.skipped);
    }

    #[test]
    fn falls_back_to_cli_when_sqlite_fails_or_is_invalid() {
        let cli = r#"noise [{"id":"c1","status":"blocked"}]"#;
        let cases: Vec<(&str, Result<CommandOutput, SourceError>)> = vec![
            ("nonzero exit", failed()),
            ("timeout", Err(SourceError::Timeout)),
            ("not json", ok("Parse error near line 1")),
            ("json object", ok(r#"{"id":"x"}"#)),
            ("non-utf8", ok(vec![0xff, 0xfe, b'['])),
        ];
        for (name, sqlite) in cases {
            let (_tmp, config) = home(&["main"], true);
            let runner = FakeCommandRunner::new([sqlite, ok(cli)]);
            let s = KanbanReader::default().refresh(&runner, &config, 0);
            let calls = runner.calls();
            assert_eq!(calls.len(), 2, "{name}");
            assert_eq!(calls[0].program, SQLITE_PROGRAM, "{name}");
            assert_eq!(calls[1].program, "hermes-fake", "{name}");
            assert_eq!(
                calls[1].args,
                ["kanban", "--board", "main", "list", "--json"],
                "{name}"
            );
            assert!(s.error.is_none(), "{name}");
            assert_eq!(s.items.len(), 1, "{name}");
            assert_eq!(s.items[0].state, ItemState::Blocked, "{name}");
            assert_eq!(s.items[0].attention.as_deref(), Some("blocked"), "{name}");
        }
    }

    #[test]
    fn both_backends_failing_keeps_stale_cards_and_reports_error() {
        let (_tmp, config) = home(&["main"], true);
        let runner = FakeCommandRunner::new([
            ok(r#"[{"id":"t1","status":"running"}]"#),
            failed(),
            Err(SourceError::Timeout),
        ]);
        let mut reader = KanbanReader::default();
        let first = reader.refresh(&runner, &config, 0);
        assert_eq!(first.items.len(), 1);
        let second = reader.refresh(&runner, &config, 1);
        assert_eq!(second.items, first.items);
        assert!(second.error.is_some());
        assert_eq!(runner.calls().len(), 3);
    }

    #[test]
    fn empty_sqlite_output_is_an_empty_board_not_a_fallback() {
        let (_tmp, config) = home(&["main"], true);
        let runner = FakeCommandRunner::new([ok("\n")]);
        let s = KanbanReader::default().refresh(&runner, &config, 0);
        assert_eq!(runner.calls().len(), 1);
        assert!(s.items.is_empty());
        assert!(s.error.is_none());
    }

    #[test]
    fn missing_db_goes_straight_to_cli_per_board() {
        let (tmp, mut config) = home(&["fast"], true);
        config.boards.push("slow".into());
        let runner = FakeCommandRunner::new([
            ok(r#"[{"id":"f","status":"done"}]"#),
            ok(r#"[{"id":"s","status":"review"}]"#),
        ]);
        let s = KanbanReader::default().refresh(&runner, &config, 0);
        let calls = runner.calls();
        assert_eq!(calls[0].program, SQLITE_PROGRAM);
        assert_eq!(calls[1].program, "hermes-fake");
        assert_eq!(calls[1].args[2], "slow");
        assert!(!board_db_path(tmp.path(), "slow").unwrap().exists());
        assert_eq!(s.items.len(), 2);
        assert_eq!(s.items[1].state, ItemState::NeedsYou);
    }

    #[test]
    fn board_names_never_escape_the_boards_directory() {
        let root = Path::new("/h");
        for bad in ["..", ".", "a/b", "../x", "a\\b", "-x", " a", ""] {
            assert!(board_db_path(root, bad).is_none(), "{bad:?}");
        }
        assert_eq!(
            board_db_path(root, "ok.v2"),
            Some(PathBuf::from("/h/kanban/boards/ok.v2/kanban.db"))
        );
        // A traversal-shaped board with a real file at the escaped path still uses the CLI.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("x")).unwrap();
        std::fs::write(tmp.path().join("x/kanban.db"), b"").unwrap();
        let board = "../../../x";
        std::fs::create_dir_all(tmp.path().join("home/kanban/boards")).unwrap();
        assert!(
            tmp.path()
                .join("home/kanban/boards")
                .join(board)
                .join("kanban.db")
                .exists(),
            "fixture must make the escaped path real"
        );
        let config = SourcesConfig {
            hermes_home: tmp.path().join("home"),
            hermes_program: "hermes-fake".into(),
            boards: vec![board.into()],
            ..Default::default()
        };
        let runner = FakeCommandRunner::new([ok("[]")]);
        KanbanReader::default().refresh(&runner, &config, 0);
        assert_eq!(runner.calls()[0].program, "hermes-fake");
    }
}
