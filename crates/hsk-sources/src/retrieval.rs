//! BM25 retrieval through qmd search; never invokes embedding or generation.
use crate::{
    CommandRunner, SourceError, SourceSnapshot, SourcesConfig, backend::checked_run, util,
};
use serde::{Deserialize, Serialize};

/// A small retrieval result suitable for attaching to a planning request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snippet {
    /// Retrieval document identifier.
    pub docid: String,
    /// BM25 score.
    pub score: f64,
    /// Source file or URI.
    pub file: String,
    /// Source line, if present.
    pub line: Option<u64>,
    /// Display title.
    pub title: String,
    /// Text clipped at a UTF-8 boundary to at most 600 bytes.
    pub snippet: String,
}
/// Cached last search result, retaining hits on command failure.
#[derive(Debug, Default)]
pub struct RetrievalReader {
    snapshot: SourceSnapshot<Snippet>,
}
impl RetrievalReader {
    /// Cached hits.
    pub fn items(&self) -> &[Snippet] {
        &self.snapshot.items
    }
    /// Search with explicit optional collection (falling back to configuration).
    pub fn search(
        &mut self,
        runner: &dyn CommandRunner,
        config: &SourcesConfig,
        query: &str,
        collection: Option<&str>,
        now: u64,
    ) -> SourceSnapshot<Snippet> {
        let policy = crate::Visibility::new(config);
        self.snapshot
            .items
            .retain(|s| !policy.is_private(&s.file) && !policy.is_private(&s.docid));
        let selected = collection.or(config.retrieval_collection.as_deref());
        if selected.is_some_and(|name| policy.is_private(name)) {
            self.snapshot = SourceSnapshot {
                fetched_ms: now,
                ..Default::default()
            };
            return self.snapshot.clone();
        }
        match search(runner, config, query, selected, &policy, now) {
            Ok(s) => self.snapshot = s,
            Err(e) => self.snapshot.failed(e, now),
        }
        self.snapshot.clone()
    }
}
fn search(
    runner: &dyn CommandRunner,
    config: &SourcesConfig,
    query: &str,
    collection: Option<&str>,
    policy: &crate::Visibility,
    now: u64,
) -> Result<SourceSnapshot<Snippet>, SourceError> {
    let n = config.retrieval_limit.to_string();
    let mut args = vec!["search", query, "-n", &n, "--json"];
    if let Some(c) = collection {
        args.extend(["-c", c]);
    }
    let bytes = checked_run(
        runner,
        &config.qmd_program,
        &args,
        config.command_timeout_secs,
    )?;
    let mut snapshot = SourceSnapshot {
        fetched_ms: now,
        ..Default::default()
    };
    for v in util::json_array(&bytes)? {
        let Some(docid) = v["docid"].as_str().filter(|s| !s.is_empty()) else {
            snapshot.skipped += 1;
            continue;
        };
        let file = util::string(&v, "file");
        if policy.is_private(&file) || policy.is_private(docid) {
            continue;
        }
        let Some(snippet) = v["snippet"].as_str() else {
            snapshot.skipped += 1;
            continue;
        };
        if snapshot.items.len() >= config.retrieval_limit {
            break;
        }
        snapshot.items.push(Snippet {
            docid: docid.into(),
            score: v["score"].as_f64().unwrap_or(0.0),
            file,
            line: v["line"].as_u64(),
            title: util::line(&util::string(&v, "title")),
            snippet: util::clip(snippet.into(), config.snippet_max_bytes.min(600)),
        });
    }
    Ok(snapshot)
}

#[cfg(test)]
mod visibility_tests {
    use super::*;
    use crate::{CommandOutput, FakeCommandRunner};

    #[test]
    fn public_retrieval_excludes_private_paths_before_collecting_and_on_stale_reads() {
        let hits = serde_json::json!([
            {"docid":"one","file":"qmd://workspace/Legal-synthetic/case.md","snippet":"private-body"},
            {"docid":"two","file":"qmd://workspace/general/item.md","snippet":"ok"}
        ]);
        let cmd = CommandOutput {
            status: 0,
            stdout: hits.to_string().into_bytes(),
            stderr: Vec::new(),
        };
        let runner = FakeCommandRunner::new([Ok(cmd), Err(SourceError::FakeUnavailable)]);
        let mut reader = RetrievalReader::default();
        let mut config = SourcesConfig {
            private_prefixes: vec!["example-person".into()],
            ..SourcesConfig::default()
        };
        let hidden = reader.search(&runner, &config, "query", Some("Example-Person-test"), 1);
        assert!(hidden.items.is_empty());
        assert!(runner.calls().is_empty());
        let visible = reader.search(&runner, &config, "query", None, 2);
        assert_eq!(visible.items.len(), 1);
        assert_eq!(visible.items[0].docid, "two");
        config.private_prefixes.push("general".into());
        let stale = reader.search(&runner, &config, "query", None, 3);
        assert!(stale.error.is_some());
        assert!(stale.items.is_empty());
    }
}
