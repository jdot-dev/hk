//! Shared bounded, read-only scanning of agent session transcripts (Claude Code, Hermes, OMP).
//!
//! Bounds (review C13): at most [`MAX_ENTRIES`] directory entries per refresh, the newest
//! `agent_limit` files, [`HEAD_BYTES`] from the start plus [`TAIL_BYTES`] from the end of each JSONL
//! file, whole-document JSON only up to [`JSON_FILE_LIMIT`], no symlink traversal, and unknown fields
//! and non-JSON lines are skipped. Only identifiers, paths, model names, timestamps and one short
//! assistant snippet are retained.
use crate::{
    FleetItem, ItemState, SourceError, SourceKind, SourceSnapshot, SourcesConfig, util,
    visibility::Visibility,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

/// Bytes read from the start of a JSONL transcript (session header records).
pub const HEAD_BYTES: u64 = 64 * 1024;
/// Bytes read from the end of a JSONL transcript (latest activity records).
pub const TAIL_BYTES: u64 = 512 * 1024;
/// Largest whole-document JSON session file that is parsed; larger files yield a metadata-only row.
pub const JSON_FILE_LIMIT: u64 = 4 * 1024 * 1024;
/// Maximum directory entries visited per source refresh.
pub const MAX_ENTRIES: usize = 20_000;
/// Maximum characters of the assistant snippet, after whitespace collapsing.
pub const SNIPPET_CHARS: usize = 120;

/// Provenance: Hermes `state.db` `sessions.model` column (the model the session was configured with).
pub const SRC_HERMES_DB_SESSION: &str = "state.db:sessions.model";
/// Provenance: `model` on a Hermes legacy session-shaped record (no `role`/`message`).
pub const SRC_HERMES_SESSION_RECORD: &str = "session.model";
/// Provenance: `model` on a Hermes legacy record whose `role`/`type` is `assistant`.
pub const SRC_HERMES_ASSISTANT: &str = "assistant.model";
/// Provenance: `message.model` of a Hermes legacy record whose `message.role` is `assistant`.
pub const SRC_HERMES_MESSAGE: &str = "message.model";
/// Provenance: `messages[].model` of an assistant element in a Hermes whole-document session.
pub const SRC_HERMES_DOC_MESSAGE: &str = "messages[].model";
/// Provenance: `model` of the latest OMP `model_change` record.
pub const SRC_OMP_MODEL_CHANGE: &str = "model_change.model";
/// Provenance: an OMP `model_change` read before an unread middle of a large transcript; a later
/// change may exist in the unread part, so it is shown but never compared.
pub const SRC_OMP_MODEL_CHANGE_HEAD: &str = "model_change.model@head";
/// Provenance: `message.model` of the latest OMP assistant message after the latest `model_change`.
pub const SRC_OMP_ASSISTANT: &str = "message.model";
/// Known evidence labels exchanged in typed fleet rows.
pub const PROVENANCE: &[&str] = &[
    SRC_HERMES_DB_SESSION,
    SRC_HERMES_SESSION_RECORD,
    SRC_HERMES_ASSISTANT,
    SRC_HERMES_MESSAGE,
    SRC_HERMES_DOC_MESSAGE,
    SRC_OMP_MODEL_CHANGE,
    SRC_OMP_MODEL_CHANGE_HEAD,
    SRC_OMP_ASSISTANT,
];

/// Requested versus observed model for one session, each with where it was read from.
///
/// `requested` comes only from session/configuration/event metadata (what was asked for);
/// `observed` comes only from explicit assistant/provider-response metadata as recorded (it is
/// not proof of the physical model behind an alias). Either may be unknown; nothing is inferred
/// from message text, titles, URLs or the network.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEvidence {
    /// Requested model, if recorded.
    pub requested: Option<String>,
    /// Provenance of `requested` (one of [`PROVENANCE`]).
    #[serde(default, deserialize_with = "evidence_source")]
    pub requested_source: Option<String>,
    /// Observed model for the latest request, if recorded by an assistant/provider record.
    pub observed: Option<String>,
    /// Provenance of `observed` (one of [`PROVENANCE`]).
    #[serde(default, deserialize_with = "evidence_source")]
    pub observed_source: Option<String>,
}

fn evidence_source<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let source = Option::<String>::deserialize(d)?;
    if source.as_deref().is_some_and(|s| !PROVENANCE.contains(&s)) {
        return Err(serde::de::Error::custom("unknown model evidence source"));
    }
    Ok(source)
}

impl ModelEvidence {
    /// True only if both models are known, the requested one is current, and they differ
    /// (ASCII case-insensitively).
    pub fn mismatch(&self) -> bool {
        match (&self.requested, &self.observed) {
            (Some(r), Some(o)) => {
                self.requested_source.as_deref() != Some(SRC_OMP_MODEL_CHANGE_HEAD)
                    && !r.eq_ignore_ascii_case(o)
            }
            _ => false,
        }
    }
    /// True if neither model is known.
    pub fn is_empty(&self) -> bool {
        self.requested.is_none() && self.observed.is_none()
    }
    /// Observed model if known, else the requested one (legacy single-model display).
    pub fn display_model(&self) -> Option<&str> {
        self.observed.as_deref().or(self.requested.as_deref())
    }
    pub(crate) fn request(&mut self, v: Option<&Value>, source: &'static str) {
        if let Some(model) = model_name(v) {
            // A changed request starts a new attempt: an earlier reply is not credited to it.
            if self.requested.as_deref() != Some(model.as_str()) {
                self.observed = None;
                self.observed_source = None;
            }
            self.requested = Some(model);
            self.requested_source = Some(source.into());
        }
    }
    pub(crate) fn observe(&mut self, v: Option<&Value>, source: &'static str) {
        if let Some(model) = model_name(v) {
            self.observed = Some(model);
            self.observed_source = Some(source.into());
        }
    }
    /// The fixed leading detail fields, `req <m|?> · obs <m|?> · src req=<p|-> obs=<p|->`.
    ///
    /// Model names never contain the ` · ` separator (see `model_name`), so these three fields
    /// cannot be confused with free text that follows them.
    pub fn fields(&self) -> String {
        format!(
            "req {} · obs {} · src req={} obs={}",
            self.requested.as_deref().unwrap_or("?"),
            self.observed.as_deref().unwrap_or("?"),
            self.requested_source.as_deref().unwrap_or("-"),
            self.observed_source.as_deref().unwrap_or("-"),
        )
    }
    /// Owner-attention reason when [`Self::mismatch`] holds.
    pub fn attention(&self) -> Option<String> {
        self.mismatch().then(|| {
            format!(
                "model mismatch: requested {}, observed {}",
                self.requested.as_deref().unwrap_or("?"),
                self.observed.as_deref().unwrap_or("?")
            )
        })
    }
    /// Display value for the requested model with its provenance.
    pub fn requested_fact(&self) -> String {
        fact(self.requested.as_deref(), self.requested_source.as_deref())
    }
    /// Display value for the observed model with its provenance.
    pub fn observed_fact(&self) -> String {
        fact(self.observed.as_deref(), self.observed_source.as_deref())
    }
}

fn fact(model: Option<&str>, source: Option<&str>) -> String {
    match (model, source) {
        (Some(m), Some(SRC_OMP_MODEL_CHANGE_HEAD)) => {
            format!("{m} ({SRC_OMP_MODEL_CHANGE_HEAD}; may be superseded, not compared)")
        }
        (Some(m), Some(s)) => format!("{m} ({s})"),
        (Some(m), None) => m.to_owned(),
        (None, _) => "? (not recorded)".into(),
    }
}

/// A sanitized model name: whitespace collapsed, `·` replaced, placeholders (`<synthetic>`, `?`,
/// `-`) rejected, clipped to 80 characters.
fn model_name(v: Option<&Value>) -> Option<String> {
    let s = nonempty(v).filter(|s| !s.starts_with('<'))?;
    let s = util::line(s).replace('·', ".");
    (s != "?" && s != "-").then(|| clip_chars(&s, 80))
}

/// Summary of one agent session transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSession {
    /// Origin of the session.
    pub source: SourceKind,
    /// Session identifier from the transcript, else derived from the file name.
    pub id: String,
    /// Working directory recorded by the session, else decoded from the folder name.
    pub project: String,
    /// Hermes profile name, when applicable.
    pub profile: Option<String>,
    /// Most recent model name, if recorded (for Hermes and OMP: observed, else requested).
    pub model: Option<String>,
    /// Requested/observed model evidence (Hermes and OMP; empty for other sources).
    pub evidence: ModelEvidence,
    /// Session title, if recorded.
    pub title: Option<String>,
    /// Short, whitespace-collapsed, truncated text of the last assistant message seen.
    pub snippet: Option<String>,
    /// File modification time, epoch milliseconds.
    pub updated_ms: u64,
    /// True if the file changed within the configured activity window.
    pub live: bool,
    /// Transcript path.
    pub path: PathBuf,
}

impl AgentSession {
    /// Source-qualified fleet key, e.g. `claude:<id>`.
    pub fn key(&self) -> String {
        format!("{}:{}", label(self.source), self.id)
    }
    /// Convert to a fleet row.
    pub fn to_item(&self) -> FleetItem {
        let title = self.title.clone().unwrap_or_else(|| {
            let base = Path::new(&self.project)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&self.project);
            match (&self.profile, base.is_empty()) {
                (Some(p), true) => p.clone(),
                (Some(p), false) => format!("{p}/{base}"),
                (None, _) => base.to_owned(),
            }
        });
        let mut item = util::row(self.key(), self.source, title);
        item.origin = crate::visibility::session_origin(self);
        let id8 = self.id.chars().take(8).collect::<String>();
        let mut detail = if matches!(self.source, SourceKind::Hermes | SourceKind::Omp) {
            item.model_evidence = Some(Box::new(self.evidence.clone()));
            item.attention = self.evidence.attention();
            format!("{} · {}", self.evidence.fields(), util::line(&id8))
        } else {
            let mut d = id8;
            if let Some(model) = &self.model {
                d.push(' ');
                d.push_str(model);
            }
            d
        };
        if let Some(snippet) = &self.snippet {
            detail.push_str(" · ");
            detail.push_str(snippet);
        }
        item.detail = util::line(&detail);
        item.updated_ms = self.updated_ms;
        item.state = if self.live {
            ItemState::Running
        } else {
            ItemState::Idle
        };
        if self.source == SourceKind::Claude && !self.project.is_empty() {
            item.open_hint = Some(format!(
                "cd {} && claude --resume {}",
                util::shell_quote(&self.project),
                util::shell_quote(&self.id)
            ));
        }
        item
    }
}

/// Suggested fleet source label for a session source.
pub fn label(source: SourceKind) -> &'static str {
    match source {
        SourceKind::Claude => "claude",
        SourceKind::Hermes => "hermes",
        SourceKind::Omp => "omp",
        SourceKind::Codex => "codex",
        SourceKind::HskRun => "hsk_run",
        SourceKind::HskTask => "hsk_task",
        SourceKind::Tmux => "tmux",
        SourceKind::Kanban => "kanban",
        SourceKind::OmhDag => "omh_dag",
        SourceKind::Cron => "cron",
        SourceKind::LocalAi => "local_ai",
    }
}

/// Fields accumulated from transcript records.
#[derive(Debug, Default, Clone)]
pub(crate) struct Acc {
    pub(crate) id: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) snippet: Option<String>,
    pub(crate) evidence: ModelEvidence,
}
impl Acc {
    pub(crate) fn set_id(&mut self, v: Option<&Value>) {
        if let Some(s) = nonempty(v)
            && self.id.is_none()
        {
            self.id = Some(clip_chars(s, 128));
        }
    }
    pub(crate) fn set_cwd(&mut self, v: Option<&Value>) {
        if let Some(s) = nonempty(v) {
            self.cwd = Some(clip_chars(s, 1024));
        }
    }
    pub(crate) fn set_model(&mut self, v: Option<&Value>) {
        // Claude marks locally generated messages with placeholder names such as "<synthetic>".
        if let Some(s) = nonempty(v).filter(|s| !s.starts_with('<')) {
            self.model = Some(clip_chars(&util::line(s), 80));
        }
    }
    pub(crate) fn set_title(&mut self, v: Option<&Value>) {
        if let Some(s) = nonempty(v) {
            self.title = Some(clip_chars(&util::line(s), 80));
        }
    }
    pub(crate) fn set_snippet(&mut self, content: Option<&Value>) {
        if let Some(text) = content.and_then(text_of) {
            let text = util::line(&text);
            if !text.is_empty() {
                self.snippet = Some(clip_chars(&text, SNIPPET_CHARS));
            }
        }
    }
}

fn nonempty(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Last text block of a message content (string, block array, or single block).
pub(crate) fn text_of(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(clip_chars(s, SNIPPET_CHARS * 8)),
        Value::Array(blocks) => blocks.iter().rev().find_map(|b| {
            let kind = b.get("type").and_then(Value::as_str);
            match (kind, b) {
                (Some("text" | "output_text"), _) | (None, Value::Object(_)) => b
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|s| clip_chars(s, SNIPPET_CHARS * 8)),
                (None, Value::String(s)) => Some(clip_chars(s, SNIPPET_CHARS * 8)),
                _ => None,
            }
        }),
        Value::Object(_) => content
            .get("text")
            .and_then(Value::as_str)
            .map(|s| clip_chars(s, SNIPPET_CHARS * 8)),
        _ => None,
    }
}

/// Truncate to `limit` characters, appending an ellipsis when shortened.
pub(crate) fn clip_chars(s: &str, limit: usize) -> String {
    match s.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_owned(),
    }
}

/// One directory tree to scan.
pub(crate) struct Root {
    pub(crate) dir: PathBuf,
    /// Depth at which transcript files live (1 = directly inside `dir`).
    pub(crate) depth: usize,
    pub(crate) profile: Option<String>,
    /// Whether `dir` itself may be a symlink (operator-configured roots); discovered roots may not.
    pub(crate) follow_root: bool,
}

/// Per-format behavior.
pub(crate) struct Spec {
    pub(crate) kind: SourceKind,
    pub(crate) accept: fn(&Path) -> bool,
    pub(crate) line: fn(&mut Acc, &Value),
    /// Whole-document handler for `.json` files; `None` skips JSON documents.
    pub(crate) document: Option<fn(&mut Acc, &Value)>,
    /// Called between the head and tail windows of a large JSONL file (records in between are
    /// unread); `None` keeps the accumulated state unchanged.
    pub(crate) gap: Option<fn(&mut Acc)>,
    pub(crate) fallback_id: fn(&Path) -> String,
    pub(crate) fallback_project: fn(&Path) -> String,
}

#[derive(Debug, Clone)]
struct Cached {
    len: u64,
    modified: u64,
    session: AgentSession,
}

/// Cached, change-detecting scanner shared by the three session readers.
#[derive(Debug, Default)]
pub(crate) struct Scanner {
    cache: BTreeMap<PathBuf, Cached>,
}

impl Scanner {
    pub(crate) fn scan(
        &mut self,
        spec: &Spec,
        roots: &[Root],
        config: &SourcesConfig,
        now: u64,
    ) -> Result<(Vec<AgentSession>, u32), SourceError> {
        let min_ms = now.saturating_sub(u64::from(config.agent_days).saturating_mul(86_400_000));
        let visibility = Visibility::new(config);
        let mut files = vec![];
        let mut skipped = 0u32;
        let mut budget = MAX_ENTRIES;
        for root in roots {
            if !root.follow_root
                && fs::symlink_metadata(&root.dir).is_ok_and(|m| m.file_type().is_symlink())
            {
                skipped = skipped.saturating_add(1);
                continue;
            }
            walk(
                &root.dir,
                root.depth,
                root.profile.as_deref(),
                spec.accept,
                &mut files,
                &mut budget,
                &mut skipped,
                true,
            )?;
        }
        files.retain(|f| f.modified >= min_ms);
        // Transcripts whose profile, encoded project folder or file name is private are dropped
        // before they are opened, and before the newest-N cut so they take no slot.
        files.retain(|f| !candidate_private(&visibility, f));
        if config.agent_days == 0 {
            files.clear();
        }
        files.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        files.truncate(config.agent_limit);
        self.cache
            .retain(|path, _| files.iter().any(|f| &f.path == path));
        let active_ms = config.agent_active_secs.saturating_mul(1000);
        let mut out = vec![];
        let mut keys = BTreeSet::new();
        for file in files {
            let fresh = self
                .cache
                .get(&file.path)
                .is_some_and(|c| c.len == file.len && c.modified == file.modified);
            if !fresh {
                match read_session(spec, &file) {
                    Ok((session, bad)) => {
                        // Malformed lines of a transcript found to be private are not counted.
                        if visibility.allows_origin(&crate::visibility::session_origin(&session)) {
                            skipped = skipped.saturating_add(bad);
                        }
                        self.cache.insert(
                            file.path.clone(),
                            Cached {
                                len: file.len,
                                modified: file.modified,
                                session,
                            },
                        );
                    }
                    // Retain the previous summary of this file, if any.
                    Err(_) => skipped = skipped.saturating_add(1),
                }
            }
            if let Some(cached) = self.cache.get(&file.path) {
                let mut session = cached.session.clone();
                // Checked before de-duplication so a private copy never shadows a public id.
                if !visibility.allows_item(&session.to_item()) {
                    continue;
                }
                session.live = now.saturating_sub(session.updated_ms) <= active_ms;
                // Files are newest first, so a duplicate id keeps its most recent transcript.
                if keys.insert(session.key()) {
                    out.push(session);
                }
            }
        }
        Ok((out, skipped))
    }
}

struct Candidate {
    path: PathBuf,
    modified: u64,
    len: u64,
    profile: Option<String>,
}

/// Privacy decided from the listing alone: the scanned profile, the (possibly encoded) project
/// folder holding the transcript, and the file stem that usually carries the session id.
fn candidate_private(visibility: &Visibility, file: &Candidate) -> bool {
    file.profile
        .as_deref()
        .is_some_and(|p| !visibility.allows_profile(p))
        || visibility.is_private_encoded(&parent_name(&file.path))
        || visibility.is_private_encoded(&stem(&file.path))
}

#[allow(clippy::too_many_arguments)]
fn walk(
    dir: &Path,
    depth: usize,
    profile: Option<&str>,
    accept: fn(&Path) -> bool,
    out: &mut Vec<Candidate>,
    budget: &mut usize,
    skipped: &mut u32,
    root: bool,
) -> Result<(), SourceError> {
    let entries = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        // An unreadable root is a source failure; an unreadable subdirectory is one skipped record.
        Err(e) if root => return Err(e.into()),
        Err(_) => {
            *skipped = skipped.saturating_add(1);
            return Ok(());
        }
    };
    for entry in entries {
        if *budget == 0 {
            return Ok(());
        }
        *budget -= 1;
        let Ok(entry) = entry else {
            *skipped = skipped.saturating_add(1);
            continue;
        };
        // file_type() does not follow symlinks; symlinked files and directories are ignored.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if depth > 1 {
            if kind.is_dir() {
                walk(
                    &path,
                    depth - 1,
                    profile,
                    accept,
                    out,
                    budget,
                    skipped,
                    false,
                )?;
            }
        } else if kind.is_file()
            && accept(&path)
            && let Ok(meta) = entry.metadata()
        {
            out.push(Candidate {
                modified: util::modified(&path),
                len: meta.len(),
                path,
                profile: profile.map(str::to_owned),
            });
        }
    }
    Ok(())
}

fn open_regular(path: &Path) -> Result<(File, u64), SourceError> {
    // O_NOFOLLOW refuses a symlink swapped in after listing; O_NONBLOCK avoids hanging on a FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(SourceError::Decode("regular session file"));
    }
    Ok((file, meta.len()))
}

fn read_exact_at(file: &mut File, start: u64, len: u64) -> Result<Vec<u8>, SourceError> {
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(len).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Complete lines of `buf`; `drop_first` discards a leading partial line, and a trailing
/// unterminated segment is returned separately so it can be tried without counting a failure.
fn split_lines(buf: &[u8], drop_first: bool) -> (Vec<&[u8]>, Option<&[u8]>) {
    let mut parts: Vec<&[u8]> = buf.split(|b| *b == b'\n').collect();
    let trailing = parts.pop().filter(|p| !p.is_empty());
    if drop_first && !parts.is_empty() {
        parts.remove(0);
    }
    (parts, trailing)
}

fn read_session(spec: &Spec, file: &Candidate) -> Result<(AgentSession, u32), SourceError> {
    let path = &file.path;
    let is_json = path.extension().and_then(|e| e.to_str()) == Some("json");
    let (mut handle, len) = open_regular(path)?;
    let mut acc = Acc::default();
    let mut skipped = 0u32;
    if is_json {
        let document = spec
            .document
            .ok_or(SourceError::Decode("session document"))?;
        // Oversized documents still produce a metadata-only row from the path and mtime.
        if len <= JSON_FILE_LIMIT {
            let bytes = read_exact_at(&mut handle, 0, len)?;
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) => document(&mut acc, &v),
                Err(_) => skipped += 1,
            }
        }
    } else {
        let apply = |acc: &mut Acc, skipped: &mut u32, line: &[u8], count: bool| {
            if line.iter().all(u8::is_ascii_whitespace) {
                return;
            }
            match serde_json::from_slice::<Value>(line) {
                Ok(v) if v.is_object() => (spec.line)(acc, &v),
                _ if count => *skipped += 1,
                _ => {}
            }
        };
        if len <= HEAD_BYTES + TAIL_BYTES {
            let buf = read_exact_at(&mut handle, 0, len)?;
            let (lines, trailing) = split_lines(&buf, false);
            for l in lines {
                apply(&mut acc, &mut skipped, l, true);
            }
            if let Some(t) = trailing {
                apply(&mut acc, &mut skipped, t, false);
            }
        } else {
            let head = read_exact_at(&mut handle, 0, HEAD_BYTES)?;
            let (lines, _) = split_lines(&head, false);
            for l in lines {
                apply(&mut acc, &mut skipped, l, true);
            }
            if let Some(gap) = spec.gap {
                gap(&mut acc);
            }
            let tail = read_exact_at(&mut handle, len - TAIL_BYTES, TAIL_BYTES)?;
            let (lines, trailing) = split_lines(&tail, true);
            for l in lines {
                apply(&mut acc, &mut skipped, l, true);
            }
            if let Some(t) = trailing {
                apply(&mut acc, &mut skipped, t, false);
            }
        }
    }
    let id = acc.id.unwrap_or_else(|| (spec.fallback_id)(path));
    if id.is_empty() {
        return Err(SourceError::Decode("session id"));
    }
    Ok((
        AgentSession {
            source: spec.kind,
            id,
            project: acc.cwd.unwrap_or_else(|| (spec.fallback_project)(path)),
            profile: file.profile.clone(),
            model: acc
                .model
                .or_else(|| acc.evidence.display_model().map(str::to_owned)),
            evidence: acc.evidence,
            title: acc.title,
            snippet: acc.snippet,
            updated_ms: file.modified,
            live: false,
            path: path.clone(),
        },
        skipped,
    ))
}

/// File stem as an identifier.
pub(crate) fn stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| clip_chars(s, 128))
        .unwrap_or_default()
}

/// Name of the directory containing the file.
pub(crate) fn parent_name(path: &Path) -> String {
    path.parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned()
}

/// True if the path has the given extension.
pub(crate) fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some(ext)
}

/// Shared reader state: scanner, cached snapshot and typed sessions.
#[derive(Debug, Default)]
pub(crate) struct ReaderState {
    scanner: Scanner,
    pub(crate) snapshot: SourceSnapshot,
    pub(crate) sessions: Vec<AgentSession>,
}
impl ReaderState {
    pub(crate) fn refresh(
        &mut self,
        spec: &Spec,
        roots: &[Root],
        config: &SourcesConfig,
        now: u64,
    ) -> SourceSnapshot {
        match self.scanner.scan(spec, roots, config, now) {
            Ok((sessions, skipped)) => {
                self.snapshot = SourceSnapshot {
                    items: sessions.iter().map(AgentSession::to_item).collect(),
                    skipped,
                    error: None,
                    fetched_ms: now,
                };
                self.sessions = sessions;
            }
            Err(e) => {
                self.snapshot.failed(e, now);
                let visibility = Visibility::new(config);
                visibility.retain(&mut self.snapshot.items);
                self.sessions
                    .retain(|s| visibility.allows_item(&s.to_item()));
            }
        }
        self.snapshot.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_chars_respects_char_boundaries() {
        assert_eq!(clip_chars("héllo", 2), "hé…");
        assert_eq!(clip_chars("hi", 2), "hi");
    }

    #[test]
    fn text_of_handles_shapes() {
        assert_eq!(text_of(&Value::from("a")), Some("a".into()));
        let blocks = serde_json::json!([
            {"type":"text","text":"first"},
            {"type":"tool_use","name":"x"},
            {"type":"text","text":"last"},
            {"type":"thinking","thinking":"hidden"}
        ]);
        assert_eq!(text_of(&blocks), Some("last".into()));
        assert_eq!(text_of(&serde_json::json!([{"type":"tool_use"}])), None);
        assert_eq!(text_of(&serde_json::json!(5)), None);
    }

    #[test]
    fn model_evidence_rules_and_round_trip() {
        let mut e = ModelEvidence::default();
        assert!(e.is_empty() && !e.mismatch() && e.attention().is_none());
        assert_eq!(e.fields(), "req ? · obs ? · src req=- obs=-");
        e.request(Some(&Value::from("  route/a\n")), SRC_OMP_MODEL_CHANGE);
        assert!(!e.mismatch(), "observed unknown");
        e.observe(Some(&Value::from("vendor · b")), SRC_OMP_ASSISTANT);
        assert_eq!(e.observed.as_deref(), Some("vendor . b"));
        assert!(e.mismatch());
        assert_eq!(e.display_model(), Some("vendor . b"));
        let back = serde_json::from_value::<ModelEvidence>(serde_json::to_value(&e).unwrap()).ok();
        assert_eq!(back.as_ref(), Some(&e));
        // Placeholders and non-strings are never models.
        for v in [
            Value::from("<synthetic>"),
            Value::from("?"),
            Value::from(" "),
            Value::from(3),
        ] {
            let mut x = ModelEvidence::default();
            x.observe(Some(&v), SRC_OMP_ASSISTANT);
            x.request(Some(&v), SRC_OMP_MODEL_CHANGE);
            assert!(x.is_empty(), "{v}");
        }
        // Changing the request drops the earlier observation; repeating it keeps it.
        e.request(Some(&Value::from("route/a")), SRC_OMP_MODEL_CHANGE);
        assert!(e.observed.is_some());
        e.request(Some(&Value::from("route/c")), SRC_OMP_MODEL_CHANGE);
        assert_eq!((e.observed.as_deref(), e.observed_source), (None, None));
    }

    #[test]
    fn split_lines_drops_partials() {
        let (lines, trailing) = split_lines(b"part\n{\"a\":1}\n{\"b\"", true);
        assert_eq!(lines, vec![&b"{\"a\":1}"[..]]);
        assert_eq!(trailing, Some(&b"{\"b\""[..]));
    }
}
