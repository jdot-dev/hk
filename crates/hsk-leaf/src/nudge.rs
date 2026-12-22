//! Write-deadline nudges: keep a leaf from spending its whole budget reading.
//!
//! A task "declares" output files through its file-based acceptance checks (`spec.accept`). When such a
//! file is still unwritten after a configurable share of the turn or wall-clock budget, the leaf adds one
//! user message telling the model to write the deliverable now. On the final turn, if a declared file is
//! still missing, the leaf offers only `write_file` and rejects every other tool for that turn.
//!
//! Thresholds come from `spec.metadata` so the shared `TaskSpec` format is unchanged; every key is
//! optional and the defaults apply when it is absent:
//!
//! | key                      | values          | default |
//! |--------------------------|-----------------|---------|
//! | `leaf.nudge`             | `on` / `off`    | `on`    |
//! | `leaf.nudge_turn_pct`    | `1`..=`100`     | `60`    |
//! | `leaf.nudge_wall_pct`    | `1`..=`100`     | `60`    |
//! | `leaf.force_final_write` | `on` / `off`    | `on`    |

use hsk_types::{AcceptCheck, TaskSpec};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

/// Metadata key that enables or disables both nudges.
pub const KEY_ENABLED: &str = "leaf.nudge";
/// Metadata key for the share of `max_turns` used before the soft nudge, in percent.
pub const KEY_TURN_PCT: &str = "leaf.nudge_turn_pct";
/// Metadata key for the share of `wall_clock_secs` used before the soft nudge, in percent.
pub const KEY_WALL_PCT: &str = "leaf.nudge_wall_pct";
/// Metadata key that enables or disables the write-only final turn.
pub const KEY_FORCE_FINAL: &str = "leaf.force_final_write";

/// Write-deadline thresholds; missing serde fields take the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NudgeConfig {
    /// Whether any nudge is sent.
    pub enabled: bool,
    /// Percent of `max_turns` already used that triggers the soft nudge.
    pub turn_pct: u8,
    /// Percent of `wall_clock_secs` already elapsed that triggers the soft nudge.
    pub wall_pct: u8,
    /// Whether the final turn offers only the write tool while a declared output is missing.
    pub force_final_write: bool,
}

impl Default for NudgeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            turn_pct: 60,
            wall_pct: 60,
            force_final_write: true,
        }
    }
}

/// An invalid nudge setting in task metadata.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("metadata {key:?} has invalid value {value:?}: expected {expected}")]
pub struct NudgeConfigError {
    /// Offending metadata key.
    pub key: String,
    /// Offending value.
    pub value: String,
    /// Accepted values.
    pub expected: &'static str,
}

impl NudgeConfig {
    /// Read the settings from task metadata, using defaults for absent keys.
    pub fn from_metadata(metadata: &BTreeMap<String, String>) -> Result<Self, NudgeConfigError> {
        let mut config = Self::default();
        if let Some(value) = metadata.get(KEY_ENABLED) {
            config.enabled = switch(KEY_ENABLED, value)?;
        }
        if let Some(value) = metadata.get(KEY_TURN_PCT) {
            config.turn_pct = percent(KEY_TURN_PCT, value)?;
        }
        if let Some(value) = metadata.get(KEY_WALL_PCT) {
            config.wall_pct = percent(KEY_WALL_PCT, value)?;
        }
        if let Some(value) = metadata.get(KEY_FORCE_FINAL) {
            config.force_final_write = switch(KEY_FORCE_FINAL, value)?;
        }
        Ok(config)
    }

    /// Whether `used` of `max` turns, or `elapsed_ms` of `wall_ms`, crosses a soft-nudge threshold.
    pub fn soft_trigger(
        &self,
        used: u32,
        max: u32,
        elapsed_ms: u64,
        wall_ms: u64,
    ) -> Option<NudgeTrigger> {
        // Integer form of used/max >= pct/100, so 60% of 5 turns triggers after 3 used turns.
        if max > 0 && u64::from(used) * 100 >= u64::from(max) * u64::from(self.turn_pct) {
            Some(NudgeTrigger::Turns)
        } else if wall_ms > 0
            && u128::from(elapsed_ms) * 100 >= u128::from(wall_ms) * u128::from(self.wall_pct)
        {
            Some(NudgeTrigger::WallClock)
        } else {
            None
        }
    }
}

fn switch(key: &str, value: &str) -> Result<bool, NudgeConfigError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        _ => Err(NudgeConfigError {
            key: key.into(),
            value: value.into(),
            expected: "on or off",
        }),
    }
}

fn percent(key: &str, value: &str) -> Result<u8, NudgeConfigError> {
    match value.trim().trim_end_matches('%').parse::<u8>() {
        Ok(n) if (1..=100).contains(&n) => Ok(n),
        _ => Err(NudgeConfigError {
            key: key.into(),
            value: value.into(),
            expected: "an integer percent from 1 to 100",
        }),
    }
}

/// Which nudge was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NudgeKind {
    /// One user message asking the model to write the deliverable now.
    WriteDeadline,
    /// A final turn on which only the write tool is offered.
    ForcedWrite,
}

/// What crossed the deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NudgeTrigger {
    /// The turn threshold.
    Turns,
    /// The wall-clock threshold.
    WallClock,
    /// The last allowed model call.
    FinalTurn,
}

/// One nudge, recorded in `events.jsonl` (as `"type":"leaf_nudge"`) and in `result.json` (`nudges`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Nudge {
    /// Event timestamp.
    pub ts: String,
    /// Task identifier.
    pub task_id: String,
    /// Model-call number the nudge precedes.
    pub turn: u32,
    /// Nudge kind.
    pub kind: NudgeKind,
    /// Threshold that fired.
    pub trigger: NudgeTrigger,
    /// Declared outputs not yet written, relative to the workdir.
    pub missing: Vec<PathBuf>,
}

/// One extra `events.jsonl` line; its JSON shape matches `hsk_types::WorkerEvent::LeafNudge`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LeafNote {
    /// A write-deadline nudge.
    LeafNudge(Nudge),
}

/// Output files declared by the task's file acceptance checks, excluding `result_file` (written from
/// the final text), in first-seen order.
pub fn expected_outputs(spec: &TaskSpec) -> Vec<PathBuf> {
    let result_file = spec.result_file.as_deref().map(normalize);
    let mut paths: Vec<PathBuf> = vec![];
    for check in &spec.accept {
        let path = match check {
            AcceptCheck::FileExists { path }
            | AcceptCheck::MinBytes { path, .. }
            | AcceptCheck::MustMatch { path, .. }
            | AcceptCheck::MustNotMatch { path, .. }
            | AcceptCheck::NoPlaceholders { path } => normalize(path),
            _ => continue,
        };
        if Some(&path) != result_file.as_ref() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Declared outputs that do not appear in `written`.
pub fn missing_outputs(expected: &[PathBuf], written: &[PathBuf]) -> Vec<PathBuf> {
    let written: Vec<PathBuf> = written.iter().map(|p| normalize(p)).collect();
    expected
        .iter()
        .filter(|p| !written.contains(p))
        .cloned()
        .collect()
}

fn normalize(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}

fn list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| format!("`{}`", p.display()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Text of the soft write-deadline message.
pub fn deadline_message(missing: &[PathBuf], turns_left: u32) -> String {
    format!(
        "Write deadline: you have used most of your budget ({turns_left} model call(s) left) and have \
         not written {}. Stop reading. Call write_file now with your best deliverable based on what you \
         already know; note any open questions inside the file.",
        list(missing)
    )
}

/// Text of the final-turn message; only the write tool is available on that turn.
pub fn final_message(missing: &[PathBuf]) -> String {
    format!(
        "Final turn: this is your last model call and {} is still missing. Only write_file is \
         available now; other tools are disabled. Write the complete deliverable in this call.",
        list(missing)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_metadata_overrides() {
        assert_eq!(
            NudgeConfig::from_metadata(&BTreeMap::new()),
            Ok(NudgeConfig::default())
        );
        let metadata = BTreeMap::from([
            (KEY_ENABLED.to_owned(), "on".to_owned()),
            (KEY_TURN_PCT.to_owned(), "75".to_owned()),
            (KEY_WALL_PCT.to_owned(), "50%".to_owned()),
            (KEY_FORCE_FINAL.to_owned(), "off".to_owned()),
        ]);
        let config = NudgeConfig::from_metadata(&metadata).unwrap();
        assert_eq!(
            config,
            NudgeConfig {
                enabled: true,
                turn_pct: 75,
                wall_pct: 50,
                force_final_write: false
            }
        );
        for (key, value) in [
            (KEY_TURN_PCT, "0"),
            (KEY_WALL_PCT, "101"),
            (KEY_ENABLED, "maybe"),
        ] {
            let metadata = BTreeMap::from([(key.to_owned(), value.to_owned())]);
            assert_eq!(NudgeConfig::from_metadata(&metadata).unwrap_err().key, key);
        }
    }

    #[test]
    fn serde_defaults_fill_missing_fields() {
        let config: NudgeConfig = serde_json::from_str(r#"{"turn_pct":80}"#).unwrap();
        assert_eq!(config.turn_pct, 80);
        assert_eq!(config.wall_pct, 60);
        assert!(config.enabled && config.force_final_write);
    }

    #[test]
    fn soft_trigger_thresholds() {
        let config = NudgeConfig::default();
        assert_eq!(config.soft_trigger(2, 5, 0, 1000), None);
        assert_eq!(
            config.soft_trigger(3, 5, 0, 1000),
            Some(NudgeTrigger::Turns)
        );
        assert_eq!(config.soft_trigger(7, 12, 0, 1000), None);
        assert_eq!(
            config.soft_trigger(8, 12, 0, 1000),
            Some(NudgeTrigger::Turns)
        );
        assert_eq!(config.soft_trigger(0, 12, 599, 1000), None);
        assert_eq!(
            config.soft_trigger(0, 12, 600, 1000),
            Some(NudgeTrigger::WallClock)
        );
    }

    #[test]
    fn expected_outputs_skip_result_file_and_judge() {
        let spec: TaskSpec = serde_json::from_value(serde_json::json!({
            "id": "t", "prompt": "p", "workdir": "/tmp",
            "policy": {"name":"p","system_prompt":"s","tool_descriptions":{}},
            "route": {"base_url":"http://127.0.0.1:1/v1","model":"m"},
            "limits": {"max_turns":3,"wall_clock_secs":5,"max_tool_output_bytes":100},
            "result_file": "answer.md",
            "accept": [
                {"type":"file_exists","path":"./a.md"},
                {"type":"min_bytes","path":"a.md","bytes":4},
                {"type":"no_placeholders","path":"answer.md"},
                {"type":"must_match","path":"b/c.txt","pattern":"x"},
                {"type":"judge","route":{"base_url":"http://127.0.0.1:1/v1","model":"j"},
                 "criteria":"c","inputs":["z.md"]}
            ]
        }))
        .unwrap();
        let expected = expected_outputs(&spec);
        assert_eq!(
            expected,
            vec![PathBuf::from("a.md"), PathBuf::from("b/c.txt")]
        );
        assert_eq!(
            missing_outputs(&expected, &[PathBuf::from("./b/c.txt")]),
            vec![PathBuf::from("a.md")]
        );
    }
}
