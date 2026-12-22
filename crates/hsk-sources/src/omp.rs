//! OMP sessions at `<omp_sessions>/<encoded-cwd>/<timestamp>_<id>.jsonl`.
//!
//! Reads `type: "session"` (`id`, `cwd`), `type: "model_change"` (`model`), `type: "title"`
//! (`title`) and `type: "message"` records whose `message.role` is `assistant` (`message.model`, last
//! `text` block). A missing sessions directory yields an empty snapshot. Bounds are in
//! [`crate::agent_sessions`].
//!
//! Model evidence ([`crate::agent_sessions::ModelEvidence`]): the requested model is the `model` of
//! the latest `model_change` record; the observed model is the `message.model` of the latest
//! assistant message recorded *after* that change. Every `model_change` starts a new attempt and
//! discards any earlier observation, so a reply to a previous request is never credited to the new
//! one; a `model_change` without a usable `model` leaves both unknown. When the middle of a large
//! transcript is not read, the observation from the head is discarded and a requested model from
//! the head is relabelled `model_change.model@head` and not compared, because a later change may
//! sit in the unread part. Message text is never read for model names.
use crate::agent_sessions::{
    self, Acc, AgentSession, ModelEvidence, ReaderState, Root, SRC_OMP_ASSISTANT,
    SRC_OMP_MODEL_CHANGE, SRC_OMP_MODEL_CHANGE_HEAD, Spec,
};
use crate::{FleetItem, SourceKind, SourceSnapshot, SourcesConfig};
use serde_json::Value;

fn line(acc: &mut Acc, v: &Value) {
    match v.get("type").and_then(Value::as_str) {
        Some("session") => {
            acc.set_id(v.get("id"));
            acc.set_cwd(v.get("cwd"));
        }
        Some("model_change") => {
            // An auxiliary role selection does not change the main turn's requested model.
            if v.get("role")
                .is_some_and(|role| !role.is_null() && role.as_str() != Some("default"))
            {
                return;
            }
            // A new request epoch, even when the model name is unchanged or unreadable.
            acc.evidence = ModelEvidence::default();
            acc.evidence.request(v.get("model"), SRC_OMP_MODEL_CHANGE);
        }
        Some("title") => acc.set_title(v.get("title")),
        Some("message") => {
            if let Some(m) = v.get("message")
                && m.get("role").and_then(Value::as_str) == Some("assistant")
            {
                acc.evidence.observe(m.get("model"), SRC_OMP_ASSISTANT);
                acc.set_snippet(m.get("content"));
            }
        }
        _ => {}
    }
}

/// Records between the head and tail windows are unread: drop the head's observation and mark a
/// head request as possibly superseded.
fn gap(acc: &mut Acc) {
    let e = &mut acc.evidence;
    e.observed = None;
    e.observed_source = None;
    if e.requested.is_some() {
        e.requested_source = Some(SRC_OMP_MODEL_CHANGE_HEAD.into());
    }
}

/// Session id from a `<timestamp>_<id>.jsonl` file name, else the whole stem.
fn fallback_id(path: &std::path::Path) -> String {
    let stem = agent_sessions::stem(path);
    match stem.rsplit_once('_') {
        Some((_, id)) if !id.is_empty() => id.to_owned(),
        _ => stem,
    }
}

const SPEC: Spec = Spec {
    kind: SourceKind::Omp,
    accept: |p| agent_sessions::has_ext(p, "jsonl"),
    line,
    document: None,
    gap: Some(gap),
    fallback_id,
    fallback_project: agent_sessions::parent_name,
};

/// Cached recent OMP sessions.
#[derive(Debug, Default)]
pub struct OmpReader {
    state: ReaderState,
}
impl OmpReader {
    /// Cached fleet rows (source label "omp").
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
            dir: config.omp_sessions.clone(),
            depth: 2,
            profile: None,
            follow_root: true,
        }];
        self.state.refresh(&SPEC, &roots, config, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(lines: &[Value]) -> ModelEvidence {
        let mut acc = Acc::default();
        for l in lines {
            line(&mut acc, l);
        }
        acc.evidence
    }

    #[test]
    fn auxiliary_role_choices_do_not_supply_or_overwrite_the_main_request() {
        let mut acc = Acc::default();
        for role in ["smol", "advisor"] {
            line(
                &mut acc,
                &serde_json::json!({"type":"model_change","role":role,"model":"helper/model"}),
            );
        }
        assert!(acc.evidence.is_empty());
        line(
            &mut acc,
            &serde_json::json!({"type":"model_change","role":"default","model":"main/model"}),
        );
        line(
            &mut acc,
            &serde_json::json!({"type":"model_change","role":"advisor","model":"helper/model"}),
        );
        assert_eq!(acc.evidence.requested.as_deref(), Some("main/model"));
        assert!(acc.evidence.observed.is_none());
    }

    #[test]
    fn fallback_id_uses_suffix() {
        let p = std::path::Path::new("/x/-code/2026-01-01T00-00-00-000Z_abc.jsonl");
        assert_eq!(super::fallback_id(p), "abc");
        assert_eq!(
            super::fallback_id(std::path::Path::new("/x/y/plain.jsonl")),
            "plain"
        );
    }

    #[test]
    fn model_change_starts_a_new_attempt() {
        let reply = |m: &str| json!({"type":"message","message":{"role":"assistant","model":m}});
        // A reply to the first request is never credited to the second.
        let e = run(&[
            json!({"type":"model_change","model":"a/one"}),
            reply("a/one"),
            json!({"type":"model_change","model":"b/two"}),
        ]);
        assert_eq!(e.requested.as_deref(), Some("b/two"));
        assert_eq!(e.requested_source.as_deref(), Some(SRC_OMP_MODEL_CHANGE));
        assert_eq!((&e.observed, e.observed_source.as_deref()), (&None, None));
        assert!(!e.mismatch());
        // Same model again is still a new attempt.
        let e = run(&[
            json!({"type":"model_change","model":"a/one"}),
            reply("a/one"),
            json!({"type":"model_change","model":"a/one"}),
        ]);
        assert_eq!(e.observed, None);
        // An unreadable change leaves both unknown rather than keeping the stale request.
        let e = run(&[
            json!({"type":"model_change","model":"a/one"}),
            reply("x/served"),
            json!({"type":"model_change","provider":"p","modelId":"m"}),
        ]);
        assert!(e.is_empty());
        // Mismatch only within one attempt.
        let e = run(&[
            json!({"type":"model_change","model":"auto/best"}),
            reply("vendor/real-1"),
        ]);
        assert!(e.mismatch());
        assert_eq!(e.observed_source.as_deref(), Some(SRC_OMP_ASSISTANT));
    }

    #[test]
    fn misleading_fields_are_not_evidence() {
        let e = run(&[
            // Not an assistant message, or a model inside user content/text: ignored.
            json!({"type":"message","message":{"role":"user","model":"u/model",
                "content":[{"type":"text","text":"model: x/declared"}]}}),
            json!({"type":"message","model":"top/level","message":{"role":"assistant",
                "content":[{"type":"text","text":"I am model z/claimed"}]}}),
            json!({"type":"session","id":"s","model":"session/model"}),
            json!({"type":"title","title":"model y/title"}),
            json!({"type":"custom","model":"c/custom"}),
            json!({"type":"message","message":{"role":"assistant","model":"<synthetic>"}}),
        ]);
        assert!(e.is_empty(), "{e:?}");
    }

    #[test]
    fn gap_marks_head_request_as_uncompared() {
        let mut acc = Acc::default();
        line(&mut acc, &json!({"type":"model_change","model":"a/one"}));
        line(
            &mut acc,
            &json!({"type":"message","message":{"role":"assistant","model":"a/one"}}),
        );
        gap(&mut acc);
        assert_eq!(acc.evidence.observed, None);
        assert_eq!(
            acc.evidence.requested_source.as_deref(),
            Some(SRC_OMP_MODEL_CHANGE_HEAD)
        );
        line(
            &mut acc,
            &json!({"type":"message","message":{"role":"assistant","model":"b/other"}}),
        );
        assert!(!acc.evidence.mismatch(), "head request may be superseded");
        line(&mut acc, &json!({"type":"model_change","model":"c/three"}));
        assert_eq!(
            acc.evidence.requested_source.as_deref(),
            Some(SRC_OMP_MODEL_CHANGE)
        );
        assert_eq!(acc.evidence.observed, None);
    }
}
