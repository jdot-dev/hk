//! Claude Code sessions at `<claude_projects>/<encoded-project>/<session-id>.jsonl`.
//!
//! Reads `sessionId`, `cwd`, and from top-level `type: "assistant"` records (sidechains excluded)
//! `message.model` and the last `text` block of `message.content`. Other record kinds, including
//! request dumps that also carry an assistant role, are ignored. Bounds are in [`crate::agent_sessions`].
use crate::agent_sessions::{self, Acc, AgentSession, ReaderState, Root, Spec};
use crate::{FleetItem, SourceKind, SourceSnapshot, SourcesConfig};
use serde_json::Value;

/// Decode a Claude project folder name (`-home-user-code`) to a path (`/home/user/code`).
///
/// The encoding maps both `/` and `.` to `-`, so this is lossy; the recorded `cwd` is preferred.
pub fn decode_project_dir(name: &str) -> String {
    if name.starts_with('-') {
        name.replace('-', "/")
    } else {
        name.to_owned()
    }
}

fn line(acc: &mut Acc, v: &Value) {
    acc.set_id(v.get("sessionId"));
    acc.set_cwd(v.get("cwd"));
    if v.get("type").and_then(Value::as_str) == Some("summary") {
        acc.set_title(v.get("summary"));
    }
    if v.get("type").and_then(Value::as_str) != Some("assistant")
        || v.get("isSidechain").and_then(Value::as_bool) == Some(true)
    {
        return;
    }
    let Some(message) = v.get("message") else {
        return;
    };
    acc.set_model(message.get("model"));
    acc.set_snippet(message.get("content"));
}

const SPEC: Spec = Spec {
    kind: SourceKind::Claude,
    accept: |p| agent_sessions::has_ext(p, "jsonl"),
    line,
    document: None,
    gap: None,
    fallback_id: agent_sessions::stem,
    fallback_project: |p| decode_project_dir(&agent_sessions::parent_name(p)),
};

/// Cached recent Claude Code sessions.
#[derive(Debug, Default)]
pub struct ClaudeReader {
    state: ReaderState,
}
impl ClaudeReader {
    /// Cached fleet rows (source label "claude").
    pub fn items(&self) -> &[FleetItem] {
        &self.state.snapshot.items
    }
    /// Cached typed session summaries, newest first.
    pub fn sessions(&self) -> &[AgentSession] {
        &self.state.sessions
    }
    /// Rescan the newest `agent_limit` transcripts modified within `agent_days`.
    pub fn refresh(&mut self, config: &SourcesConfig, now: u64) -> SourceSnapshot {
        let roots = [Root {
            dir: config.claude_projects.clone(),
            depth: 2,
            profile: None,
            follow_root: true,
        }];
        self.state.refresh(&SPEC, &roots, config, now)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn decodes_folder_names() {
        assert_eq!(super::decode_project_dir("-home-u-code"), "/home/u/code");
        assert_eq!(super::decode_project_dir("plain"), "plain");
    }
}
