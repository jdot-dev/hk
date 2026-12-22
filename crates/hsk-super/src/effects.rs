//! Side-effect evidence for retries, attempt history, and requested-versus-served model attribution.

use hsk_types::{ModelRoute, Status, TaskResult, ToolName, WorkerEvent};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Error kind given to a retryable failure whose side effects cannot be discarded.
pub const RETRY_BLOCKED_SIDE_EFFECTS: &str = "retry_blocked_side_effects";
/// Sidecar in the task directory where an unconfined adapter lists tool names it observed.
pub const TOOL_USES_FILE: &str = "tool-uses.json";
/// Per-task attempt history written by the supervisor.
pub const ATTEMPTS_FILE: &str = "attempts.json";
/// Pristine copy of a confined task's inputs, taken before its first attempt.
pub(crate) const INPUTS_DIR: &str = "inputs";

/// Most entries scanned or copied from one workdir; beyond this, evidence is unknown.
const MAX_ENTRIES: usize = 10_000;
/// Most bytes copied into a pristine input snapshot.
const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;

/// Tool names reported by unconfined workers that only read state.
const READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "list_files",
    "search",
    "search_files",
    "web_search",
    "web_extract",
    "session_search",
    "vision_analyze",
];

/// What an attempt left behind that a retry could repeat.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SideEffects {
    /// Workdir paths created, modified, or deleted during the attempt (exclusive workdirs only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jail_changes: Vec<PathBuf>,
    /// Files the worker reported writing, relative to the workdir.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reported_files: Vec<PathBuf>,
    /// Mutating jailed tool calls recorded in the attempt's events.
    #[serde(default)]
    pub mutating_tool_calls: u32,
    /// Tools an unconfined worker reported using that may mutate state outside any jail.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unconfined_tool_uses: Vec<String>,
}

impl SideEffects {
    /// True when no evidence of a side effect was observed.
    pub fn is_empty(&self) -> bool {
        self.jail_changes.is_empty()
            && self.reported_files.is_empty()
            && self.mutating_tool_calls == 0
            && self.unconfined_tool_uses.is_empty()
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.jail_changes.is_empty() {
            parts.push(format!("{} workdir change(s)", self.jail_changes.len()));
        }
        if !self.reported_files.is_empty() {
            parts.push(format!(
                "{} reported file write(s)",
                self.reported_files.len()
            ));
        }
        if self.mutating_tool_calls > 0 {
            parts.push(format!(
                "{} mutating tool call(s)",
                self.mutating_tool_calls
            ));
        }
        if !self.unconfined_tool_uses.is_empty() {
            parts.push(format!(
                "unconfined tool use: {}",
                self.unconfined_tool_uses.join(", ")
            ));
        }
        parts.join("; ")
    }
}

/// What the supervisor did after an attempt finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptAction {
    /// The attempt is the task's final result.
    Final,
    /// Retried in the same workdir; no side effects were observed.
    Retry,
    /// Retried from a fresh jail copy of the original inputs; this attempt's side effects were discarded.
    RetryFreshJail,
    /// Not retried because side effects could not be discarded; the task failed.
    RetryBlocked,
}

/// One attempt in `attempts.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// Attempt number, starting at one.
    pub attempt: u32,
    /// Workdir the attempt ran in.
    pub workdir: PathBuf,
    /// Status the worker returned.
    pub status: Status,
    /// Error kind the worker returned, before any supervisor override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    /// Observed side-effect evidence (only collected when a retry was considered).
    #[serde(default)]
    pub side_effects: SideEffects,
    /// True when the next attempt started from a fresh copy and these side effects were dropped.
    #[serde(default)]
    pub side_effects_discarded: bool,
    /// Supervisor decision.
    pub action: AttemptAction,
    /// Next attempt's workdir when it differs from this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_workdir: Option<PathBuf>,
}

/// Requested route versus models observed serving a task.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelAttribution {
    /// Model named in the task route.
    pub requested_model: String,
    /// Base URL named in the task route.
    pub requested_base_url: String,
    /// Distinct models the worker observed, in order of first use.
    pub served_models: Vec<String>,
    /// Set when the served family differs from the requested one, or nothing was observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Coarse family from a route ID or served model filename.
pub fn model_family(model: &str) -> String {
    let base = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase();
    // Both llama.cpp weights filenames and route aliases use the Ternary-Bonsai name.
    if base == "ternary-bonsai" || base.starts_with("ternary-bonsai-") {
        return "bonsai".into();
    }
    let family: String = base
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if family.is_empty() { base } else { family }
}

/// Compare the requested route with the served models of one result.
pub fn attribute(route: &ModelRoute, result: &TaskResult) -> ModelAttribution {
    let wanted = model_family(&route.model);
    let foreign: Vec<&str> = result
        .served_models
        .iter()
        .filter(|m| model_family(m) != wanted)
        .map(String::as_str)
        .collect();
    let warning = if !foreign.is_empty() {
        Some(format!(
            "served {} is not the requested {} family (requested {})",
            foreign.join(", "),
            wanted,
            route.model
        ))
    } else if result.served_models.is_empty() && result.turns > 0 {
        Some(format!(
            "served model not reported by the worker (requested {})",
            route.model
        ))
    } else {
        None
    };
    ModelAttribution {
        requested_model: route.model.clone(),
        requested_base_url: route.base_url.clone(),
        served_models: result.served_models.clone(),
        warning,
    }
}

/// Size and modification time per regular file or symlink, relative to the workdir.
pub(crate) type Manifest = BTreeMap<PathBuf, (u64, u128)>;

/// Walk `root`, skipping `exclude` (the run directory) and returning None past the entry cap.
pub(crate) fn scan(root: &Path, exclude: &Path) -> Option<Manifest> {
    let mut manifest = Manifest::new();
    let mut stack = vec![PathBuf::new()];
    let mut seen = 0usize;
    while let Some(rel) = stack.pop() {
        let dir = root.join(&rel);
        for entry in fs::read_dir(&dir).ok()? {
            let entry = entry.ok()?;
            seen += 1;
            if seen > MAX_ENTRIES {
                return None;
            }
            let path = entry.path();
            if same_path(&path, exclude) {
                continue;
            }
            let meta = fs::symlink_metadata(&path).ok()?;
            let child = rel.join(entry.file_name());
            if meta.is_dir() {
                stack.push(child);
            } else {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                manifest.insert(child, (meta.len(), mtime));
            }
        }
    }
    Some(manifest)
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Paths that differ between two manifests.
pub(crate) fn diff(before: &Manifest, after: &Manifest) -> Vec<PathBuf> {
    let mut changed: Vec<PathBuf> = after
        .iter()
        .filter(|(path, meta)| before.get(*path) != Some(*meta))
        .map(|(path, _)| path.clone())
        .chain(
            before
                .keys()
                .filter(|path| !after.contains_key(*path))
                .cloned(),
        )
        .collect();
    changed.sort();
    changed
}

/// Copy `src` into the new directory `dst`, skipping `exclude`; false when over the size caps.
pub(crate) fn copy_tree(src: &Path, dst: &Path, exclude: &Path) -> std::io::Result<bool> {
    fs::create_dir(dst)?;
    let mut stack = vec![PathBuf::new()];
    let (mut entries, mut bytes) = (0usize, 0u64);
    while let Some(rel) = stack.pop() {
        for entry in fs::read_dir(src.join(&rel))? {
            let entry = entry?;
            entries += 1;
            let path = entry.path();
            if same_path(&path, exclude) || same_path(&path, dst) {
                continue;
            }
            let child = rel.join(entry.file_name());
            let meta = fs::symlink_metadata(&path)?;
            if entries > MAX_ENTRIES {
                return Ok(false);
            }
            if meta.is_dir() {
                fs::create_dir(dst.join(&child))?;
                stack.push(child);
            } else if meta.file_type().is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(&path)?, dst.join(&child))?;
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                if bytes > MAX_SNAPSHOT_BYTES {
                    return Ok(false);
                }
                fs::copy(&path, dst.join(&child))?;
            }
        }
    }
    Ok(true)
}

/// Count mutating jailed tool calls after the last `started` event in an events file.
pub(crate) fn mutating_tool_calls(events: &Path) -> u32 {
    let Ok(file) = fs::File::open(events) else {
        return 0;
    };
    let mut count = 0u32;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        match serde_json::from_str::<WorkerEvent>(&line) {
            Ok(WorkerEvent::Started { .. }) => count = 0,
            Ok(WorkerEvent::ToolCall {
                tool: ToolName::WriteFile,
                ..
            }) => count = count.saturating_add(1),
            _ => {}
        }
    }
    count
}

/// Mutating tool names an unconfined worker reported in its sidecar.
pub(crate) fn unconfined_tool_uses(dir: &Path) -> Vec<String> {
    let names: Vec<String> = fs::read(dir.join(TOOL_USES_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut mutating: Vec<String> = Vec::new();
    for name in names {
        if !READ_ONLY_TOOLS.contains(&name.as_str()) && !mutating.contains(&name) {
            mutating.push(name);
        }
    }
    mutating
}

/// Replace a retryable failure with a terminal `retry_blocked_side_effects` failure.
pub(crate) fn block(result: &mut TaskResult, effects: &SideEffects) {
    let previous = result
        .error
        .as_ref()
        .map(|e| format!("{}: {}", e.kind, e.message))
        .unwrap_or_else(|| "failed".into());
    result.status = Status::Failed;
    result.error = Some(hsk_types::ErrorInfo {
        retry_after_ms: None,
        kind: RETRY_BLOCKED_SIDE_EFFECTS.into(),
        message: format!(
            "retry blocked: the failed attempt had side effects that cannot be discarded ({}); \
             original error {previous}",
            effects.describe()
        ),
        retryable: false,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn families_compare_leading_letters_of_last_segment() {
        assert_eq!(model_family("openai/gpt-4o-mini"), "gpt");
        assert_eq!(model_family("Qwen3-Coder-30B"), "qwen");
        assert_eq!(model_family("claude-sonnet-4"), "claude");
        assert_eq!(model_family("42"), "42");
    }

    #[test]
    fn bonsai_gguf_matches_the_requested_bonsai_family() {
        let requested = model_family("bonsai-2.5-27b-abliterated");
        let served = model_family("/models/Ternary-Bonsai-2.5-27B-Uncensored-PTQ1_0-mtp.gguf");
        assert_eq!(served, requested);
        assert_eq!(model_family("ternary-bonsai-2.5-27b"), served);
        assert_ne!(model_family("ternary-bonsaix-2.5"), requested);
        assert_ne!(
            model_family("/models/bonsai/Ternary-Other-27B.gguf"),
            requested
        );
    }

    #[test]
    fn manifest_diff_and_copy_skip_excluded_dir() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("w");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("run")).unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(root.join("sub/b.txt"), "b").unwrap();
        let exclude = root.join("run");
        let before = scan(&root, &exclude).unwrap();
        fs::write(root.join("run/noise"), "x").unwrap();
        assert!(diff(&before, &scan(&root, &exclude).unwrap()).is_empty());
        fs::write(root.join("c.txt"), "c").unwrap();
        fs::remove_file(root.join("a.txt")).unwrap();
        let after = scan(&root, &exclude).unwrap();
        assert_eq!(
            diff(&before, &after),
            vec![PathBuf::from("a.txt"), PathBuf::from("c.txt")]
        );
        let copy = temp.path().join("copy");
        assert!(copy_tree(&root, &copy, &exclude).unwrap());
        assert_eq!(fs::read_to_string(copy.join("sub/b.txt")).unwrap(), "b");
        assert!(!copy.join("run").exists());
    }
}
