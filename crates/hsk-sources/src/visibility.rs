//! Public visibility: structured origin of fleet rows and the privacy policy applied to them.
//!
//! Privacy is decided only from structured identity: profile, board, owner, project, workspace,
//! session and source-relative path components recorded by a reader in [`Origin`], plus the
//! identifiers encoded in a row's source-qualified key (for rows built before `origin` existed).
//! Free-text titles, details, attention text and transcript bodies are never inspected, and no
//! owner is guessed.
//!
//! A name or path component is private when, trimmed and case-folded, it starts with one of
//! the generic compiled [`DEFAULT_PRIVATE_PREFIXES`] or of the owner's configured
//! [`SourcesConfig::private_prefixes`]. Configured entries are added to the defaults; only
//! `private_prefixes_replace_defaults = true` drops them. No personal identifier is compiled in.
//! The exact exclusions `hermes_exclude_profiles` and `exclude_boards` apply independently and
//! are additive to [`DEFAULT_EXCLUSIONS`] when a configuration is loaded.
//!
//! Callers that aggregate rows (counts, briefs, Needs You) filter with [`allows_item`] or
//! [`Visibility::allows_item`] before counting, so private rows never reach a count either.
use crate::{FleetItem, SourceSnapshot, SourcesConfig, agent_sessions::AgentSession};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

/// Generic compiled case-insensitive prefixes of private structured identifiers and path
/// components. Personal names and case numbers belong in configuration, never here.
pub const DEFAULT_PRIVATE_PREFIXES: [&str; 1] = ["legal"];

/// Generic compiled exact exclusions for boards and Hermes profiles.
pub const DEFAULT_EXCLUSIONS: [&str; 1] = ["legal"];

/// Warning shown at start and in the sources overlay when the owner configured no prefixes.
pub const NO_PERSONAL_PREFIXES_WARNING: &str = "no personal private prefixes configured";

/// Insert the missing `defaults` ahead of the configured entries, compared case-insensitively.
pub fn add_defaults(list: &mut Vec<String>, defaults: &[&str]) {
    let missing: Vec<String> = defaults
        .iter()
        .filter(|d| !list.iter().any(|e| fold(e) == fold(d)))
        .map(|d| (*d).to_owned())
        .collect();
    list.splice(0..0, missing);
}

/// Folded, sorted prefixes in force: compiled defaults plus configured entries, unless
/// `private_prefixes_replace_defaults` is set.
pub fn effective_private_prefixes(config: &SourcesConfig) -> Vec<String> {
    let mut prefixes = folded(&config.private_prefixes);
    if !config.private_prefixes_replace_defaults {
        prefixes.extend(DEFAULT_PRIVATE_PREFIXES.map(str::to_owned));
    }
    prefixes.sort();
    prefixes.dedup();
    prefixes
}

/// [`NO_PERSONAL_PREFIXES_WARNING`] when configuration adds nothing beyond the compiled defaults.
pub fn personal_prefix_warning(config: &SourcesConfig) -> Option<&'static str> {
    folded(&config.private_prefixes)
        .iter()
        .all(|p| DEFAULT_PRIVATE_PREFIXES.contains(&p.as_str()))
        .then_some(NO_PERSONAL_PREFIXES_WARNING)
}

/// Structured identity and ownership of a fleet row, as recorded by its source.
///
/// Every field is optional and omitted from JSON when absent, so rows serialized before this
/// type existed still decode (as an empty origin) and empty origins serialize as before.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Origin {
    /// Hermes profile that the source explicitly records as owning or running the item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Profile directory the item was found beneath: where it was scanned, not who owns it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_profile: Option<String>,
    /// Explicit owner or tenant recorded by the source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Kanban board.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// Project identifier or project working directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Workspace path or name (for tmux, the window name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Session or run identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Location beneath the source's configured root, as `/`-separated components.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Recognized task-spec ownership fields kept for policy rechecks, including overlapping identifiers.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub task_scope: BTreeMap<String, String>,
}

impl Origin {
    /// Record only recognized task ownership fields. Free-form task metadata never enters a row.
    pub(crate) fn apply_task_scope(&mut self, metadata: &serde_json::Value) {
        let metadata: BTreeMap<_, _> = SCOPE_KEYS
            .iter()
            .filter_map(|key| {
                metadata[*key]
                    .as_str()
                    .and_then(nonempty)
                    .map(|v| ((*key).to_owned(), v))
            })
            .collect();
        let field = |key: &str| metadata.get(key).cloned();
        self.profile = field("profile").or_else(|| field("profile_name"));
        self.scan_profile = field("scan_profile");
        self.board = field("board");
        self.owner = field("owner").or_else(|| field("tenant"));
        self.project = field("project").or_else(|| field("project_id"));
        self.task_scope = metadata;
    }

    /// True when no structured identity was recorded.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Trimmed text, or `None` when empty.
pub(crate) fn nonempty(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// Compiled visibility policy for one configuration; cheap to query per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visibility {
    prefixes: Vec<String>,
    profiles: Vec<String>,
    boards: Vec<String>,
    roots: Vec<PathBuf>,
}

impl Default for Visibility {
    /// The policy of the default configuration: built-in prefixes and default exclusions.
    fn default() -> Self {
        Self::new(&SourcesConfig::default())
    }
}

fn fold(s: &str) -> String {
    s.trim().to_lowercase()
}
fn folded(list: &[String]) -> Vec<String> {
    list.iter()
        .map(String::as_str)
        .map(fold)
        .filter(|s| !s.is_empty())
        .collect()
}

const SCOPE_KEYS: &[&str] = &[
    "id",
    "profile",
    "profile_name",
    "scan_profile",
    "board",
    "owner",
    "tenant",
    "project",
    "project_id",
    "cwd",
    "workdir",
    "workspace",
    "workspace_path",
    "session",
    "session_id",
    "path",
];

impl Visibility {
    fn allows_scope_value(&self, key: &str, value: &str) -> bool {
        match key {
            "profile" | "profile_name" | "scan_profile" => self.allows_profile(value),
            "board" => self.allows_board(value),
            "path" => !self.is_private_path(Path::new(value)),
            _ => !self.is_private(value),
        }
    }

    /// Compile the chosen prefix list and the independent exact exclusions.
    pub fn new(config: &SourcesConfig) -> Self {
        Self {
            prefixes: effective_private_prefixes(config),
            profiles: folded(&config.hermes_exclude_profiles),
            boards: folded(&config.exclude_boards),
            roots: vec![
                config.runs_root.clone(),
                config.hermes_home.clone(),
                config.codex_sessions.clone(),
                config.claude_projects.clone(),
                config.omp_sessions.clone(),
            ],
        }
    }

    fn private_component(&self, component: &str) -> bool {
        let component = fold(component);
        !component.is_empty() && self.prefixes.iter().any(|p| component.starts_with(p))
    }

    /// True if any `/`- or `\`-separated component of a structured name starts with a private prefix.
    pub fn is_private(&self, value: &str) -> bool {
        value.split(['/', '\\']).any(|c| self.private_component(c))
    }

    /// True for a lossy encoded directory or file name (Claude `-home-u-x`, OMP folders,
    /// `<timestamp>_<id>` stems) containing a private prefix at the start or after `-`, `_`, `.`
    /// or a space. Cautious: it may hide a public name sharing such a segment.
    pub fn is_private_encoded(&self, name: &str) -> bool {
        let lower = name.to_lowercase();
        lower.char_indices().any(|(i, _)| {
            lower[..i]
                .chars()
                .next_back()
                .is_none_or(|c| "-_. /\\".contains(c))
                && self
                    .prefixes
                    .iter()
                    .any(|p| lower[i..].starts_with(p.as_str()))
        })
    }

    /// Check explicit identity fields on an HK spec or OMH graph node, without using its label.
    pub fn allows_record(&self, value: &serde_json::Value) -> bool {
        [value, &value["metadata"]].iter().all(|record| {
            SCOPE_KEYS.iter().all(|key| {
                record[*key]
                    .as_str()
                    .is_none_or(|v| self.allows_scope_value(key, v))
            })
        })
    }

    /// True if a source path is private, judged by its components beneath the longest matching
    /// configured source root, or by every component when it lies outside all of them.
    pub fn is_private_path(&self, path: &Path) -> bool {
        let relative = self
            .roots
            .iter()
            .filter_map(|root| {
                path.strip_prefix(root)
                    .ok()
                    .map(|rel| (root.components().count(), rel))
            })
            .max_by_key(|(depth, _)| *depth)
            .map_or(path, |(_, rel)| rel);
        relative.components().any(|c| match c {
            Component::Normal(s) => self.private_component(&s.to_string_lossy()),
            _ => false,
        })
    }

    /// True if a Hermes profile name is listed in `hermes_exclude_profiles`.
    pub fn is_excluded_profile(&self, name: &str) -> bool {
        self.profiles.contains(&fold(name))
    }

    /// True if a board name is listed in `exclude_boards`.
    pub fn is_excluded_board(&self, name: &str) -> bool {
        self.boards.contains(&fold(name))
    }

    /// A profile is public when it is neither private nor explicitly excluded.
    pub fn allows_profile(&self, name: &str) -> bool {
        !self.is_private(name) && !self.is_excluded_profile(name)
    }

    /// A board is public when it is neither private nor explicitly excluded.
    pub fn allows_board(&self, name: &str) -> bool {
        !self.is_private(name) && !self.is_excluded_board(name)
    }

    /// True when every recorded structured identifier of an origin is public.
    pub fn allows_origin(&self, origin: &Origin) -> bool {
        if !origin
            .task_scope
            .iter()
            .all(|(key, value)| self.allows_scope_value(key, value))
        {
            return false;
        }
        let profiles = [&origin.profile, &origin.scan_profile];
        if profiles
            .into_iter()
            .flatten()
            .any(|p| !self.allows_profile(p))
        {
            return false;
        }
        if origin
            .board
            .as_deref()
            .is_some_and(|b| !self.allows_board(b))
        {
            return false;
        }
        ![
            &origin.owner,
            &origin.project,
            &origin.workspace,
            &origin.session,
            &origin.path,
        ]
        .into_iter()
        .flatten()
        .any(|v| self.is_private(v))
    }

    /// True when the structured identifiers in a source-qualified key are public.
    ///
    /// Recognizes `runs:<dir>[:task:<id>]`, `omh_dag:<file>[:node:<id>]`, `kanban:<board>:<id>`,
    /// `tmux:<session>:<window>.<pane>` and `hermes:[<profile>:]<id>`; any other key has every
    /// component after its label checked.
    pub fn allows_key(&self, key: &str) -> bool {
        let Some((label, rest)) = key.split_once(':') else {
            return !self.is_private(key);
        };
        match label {
            "runs" => {
                let (dir, task) = match rest.rsplit_once(":task:") {
                    Some((dir, task)) => (dir, Some(task)),
                    None => (rest, None),
                };
                !self.is_private_path(Path::new(dir)) && task.is_none_or(|t| !self.is_private(t))
            }
            "omh_dag" => {
                let (file, node) = match rest.split_once(":node:") {
                    Some((file, node)) => (file, Some(node)),
                    None => (rest, None),
                };
                !self.is_private_path(Path::new(file)) && node.is_none_or(|n| !self.is_private(n))
            }
            "kanban" => match rest.split_once(':') {
                Some((board, id)) => self.allows_board(board) && !self.is_private(id),
                None => self.allows_board(rest),
            },
            "tmux" => !self.is_private(rest.split_once(':').map_or(rest, |(s, _)| s)),
            "hermes" => match rest.split_once(':') {
                Some((profile, id)) => self.allows_profile(profile) && !self.is_private(id),
                None => !self.is_private(rest),
            },
            _ => !rest.split(':').any(|part| self.is_private(part)),
        }
    }

    /// True when a row may appear in public views: its origin, key and parent key are public.
    pub fn allows_item(&self, item: &FleetItem) -> bool {
        self.allows_origin(&item.origin)
            && self.allows_key(&item.key)
            && item.parent.as_deref().is_none_or(|p| self.allows_key(p))
    }

    /// Drop private rows in place.
    pub fn retain(&self, items: &mut Vec<FleetItem>) {
        items.retain(|i| self.allows_item(i));
    }
}

/// True when a row may appear in public views, counts and aggregates for this configuration.
pub fn allows_item(config: &SourcesConfig, item: &FleetItem) -> bool {
    Visibility::new(config).allows_item(item)
}

/// Drop private rows in place; use before counting or aggregating.
pub fn retain_public(config: &SourcesConfig, items: &mut Vec<FleetItem>) {
    Visibility::new(config).retain(items);
}

/// A snapshot with private rows removed; the skipped count and error are left unchanged.
pub fn public_snapshot(config: &SourcesConfig, mut snapshot: SourceSnapshot) -> SourceSnapshot {
    retain_public(config, &mut snapshot.items);
    snapshot
}

/// True when a structured identifier (job id, model id, session id, path) is public.
pub fn allows_identifier(config: &SourcesConfig, value: &str) -> bool {
    !Visibility::new(config).is_private(value)
}

/// Structured origin of an agent session: its scanned profile, project directory and id.
pub fn session_origin(session: &AgentSession) -> Origin {
    Origin {
        scan_profile: session.profile.as_deref().and_then(nonempty),
        project: nonempty(&session.project),
        session: nonempty(&session.id),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ItemState, SourceKind};

    /// Defaults plus obviously synthetic owner prefixes, as an owner's configuration would add.
    fn synthetic() -> SourcesConfig {
        SourcesConfig {
            private_prefixes: vec!["Example-Person".into(), "00-X-000".into()],
            ..Default::default()
        }
    }

    fn item(key: &str, origin: Origin) -> FleetItem {
        FleetItem {
            key: key.into(),
            source: SourceKind::HskTask,
            title: "Legal example-person 00-x-000 title text is never inspected".into(),
            state: ItemState::Running,
            detail: "legal detail".into(),
            updated_ms: 0,
            attention: Some("example-person".into()),
            model_evidence: None,
            open_hint: None,
            parent: None,
            origin,
        }
    }

    #[test]
    fn compiled_defaults_are_generic_and_contain_no_personal_identifier() {
        assert_eq!(DEFAULT_PRIVATE_PREFIXES, ["legal"]);
        let v = Visibility::default();
        assert!(v.is_private("Legal-Desk"));
        assert!(!v.is_private("Example-Person"));
        assert!(!v.is_private("00-X-000"));
    }

    #[test]
    fn default_prefixes_are_case_insensitive_component_prefixes() {
        let v = Visibility::new(&synthetic());
        for private in [
            "legal",
            "Legal-Desk",
            " LEGAL ",
            "EXAMPLE-PERSON",
            "example-person_notes",
            "00-X-000",
            "00-x-000-review",
            "/home/u/legal-desk/x",
            "a/Example-Person/b",
        ] {
            assert!(v.is_private(private), "{private:?}");
        }
        for public in [
            "",
            "general",
            "illegal",
            "paralegal",
            "/home/u/code/x",
            "00-x-00",
            "my-example-person",
        ] {
            assert!(!v.is_private(public), "{public:?}");
        }
    }

    #[test]
    fn flagged_prefixes_replace_defaults_and_exclusions_are_kept() {
        let config = SourcesConfig {
            private_prefixes: vec![" Acme ".into(), "".into()],
            private_prefixes_replace_defaults: true,
            hermes_exclude_profiles: vec!["Ops".into()],
            exclude_boards: vec!["archive".into()],
            ..Default::default()
        };
        let v = Visibility::new(&config);
        assert!(v.is_private("acme-client"));
        assert!(!v.is_private("legal"));
        assert!(!v.is_private("ops"));
        assert!(!v.allows_profile("ops"));
        assert!(v.allows_profile("coder"));
        assert!(!v.allows_board("Archive"));
        assert!(v.allows_board("legal-2026"));
        assert!(v.allows_board("default"));
    }

    #[test]
    fn configured_prefixes_are_added_to_the_defaults() {
        let config = SourcesConfig {
            private_prefixes: vec!["Acme".into()],
            ..Default::default()
        };
        let v = Visibility::new(&config);
        assert!(v.is_private("acme-client"));
        assert!(v.is_private("legal"));
        assert_eq!(personal_prefix_warning(&config), None);
        assert_eq!(
            personal_prefix_warning(&SourcesConfig::default()),
            Some(NO_PERSONAL_PREFIXES_WARNING)
        );
    }

    #[test]
    fn encoded_names_match_at_segment_boundaries() {
        let v = Visibility::new(&synthetic());
        assert!(v.is_private_encoded("-home-u-00-x-000-case"));
        assert!(v.is_private_encoded("-home-u-Legal-desk"));
        assert!(v.is_private_encoded("2026-01-01T00-00-00_example-person1"));
        assert!(!v.is_private_encoded("-home-u-code-hsk"));
        assert!(!v.is_private_encoded("-home-u-illegalese"));
    }

    #[test]
    fn paths_are_judged_beneath_the_configured_root() {
        let config = SourcesConfig {
            runs_root: PathBuf::from("/srv/example-person-home/runs"),
            ..synthetic()
        };
        let v = Visibility::new(&config);
        assert!(!v.is_private_path(Path::new("/srv/example-person-home/runs/r1")));
        assert!(v.is_private_path(Path::new("/srv/example-person-home/runs/legal-r2")));
        assert!(
            v.is_private_path(Path::new("/elsewhere/example-person/r3")),
            "outside every root, all components count"
        );
    }

    #[test]
    fn origin_fields_decide_and_text_is_ignored() {
        let v = Visibility::new(&synthetic());
        assert!(v.allows_item(&item("hsk_task:x", Origin::default())));
        for origin in [
            Origin {
                profile: Some("Legal".into()),
                ..Default::default()
            },
            Origin {
                scan_profile: Some("legal".into()),
                ..Default::default()
            },
            Origin {
                owner: Some("Example-Person".into()),
                ..Default::default()
            },
            Origin {
                board: Some("legal".into()),
                ..Default::default()
            },
            Origin {
                project: Some("/home/u/00-X-000/app".into()),
                ..Default::default()
            },
            Origin {
                workspace: Some("legal-desk".into()),
                ..Default::default()
            },
            Origin {
                session: Some("example-person-1".into()),
                ..Default::default()
            },
            Origin {
                path: Some("run/legal".into()),
                ..Default::default()
            },
        ] {
            let mut row = item("x:1", origin.clone());
            assert!(!v.allows_item(&row), "{origin:?}");
            row.title = "Public release".into();
            assert!(!v.allows_item(&row), "a title change exposed {origin:?}");
        }
        let public = Origin {
            profile: Some("coder".into()),
            board: Some("default".into()),
            project: Some("/home/u/code/app".into()),
            session: Some("s1".into()),
            ..Default::default()
        };
        assert!(v.allows_item(&item("x:1", public)));
    }

    #[test]
    fn missing_origin_falls_back_to_structured_keys() {
        let config = SourcesConfig {
            runs_root: PathBuf::from("/r"),
            hermes_home: PathBuf::from("/h"),
            ..synthetic()
        };
        let v = Visibility::new(&config);
        for key in [
            "runs:/r/legal-run",
            "runs:/r/ok:task:Example-Person-task",
            "omh_dag:/h/profiles/legal/omh/runtime/dag/d/g.json",
            "omh_dag:/h/profiles/p/omh/runtime/dag/d/g.json:node:00-x-000",
            "kanban:Legal:1",
            "kanban:legal-2026:1",
            "tmux:example-person:0.1",
            "hermes:legal:s1",
            "hermes:coder:legal-s2",
            "claude:example-person-session",
            "cron:legal-sweep",
        ] {
            assert!(!v.allows_item(&item(key, Origin::default())), "{key}");
        }
        for key in [
            "runs:/r/run-1",
            "runs:/r/run-1:task:t1",
            "omh_dag:/h/profiles/p/omh/runtime/dag/d/g.json:node:a",
            "kanban:default:1",
            "tmux:dev:0.1",
            "hermes:coder:s1",
            "hermes:s1",
            "codex:abc",
            "local_ai:qwen",
            "plain",
        ] {
            assert!(v.allows_item(&item(key, Origin::default())), "{key}");
        }
        let mut child = item("runs:/r/run-1:task:t1", Origin::default());
        child.parent = Some("runs:/r/legal-run".into());
        assert!(!v.allows_item(&child), "a private parent hides the child");
    }

    #[test]
    fn origin_serialization_is_additive() {
        let old = r#"{"key":"k","source":"tmux","title":"t","state":"idle","detail":"",
            "updated_ms":0,"attention":null,"open_hint":null,"parent":null}"#;
        let decoded: FleetItem = serde_json::from_str(old).unwrap();
        assert!(decoded.origin.is_empty());
        let encoded = serde_json::to_string(&decoded).unwrap();
        assert!(!encoded.contains("origin"), "{encoded}");
        let with = FleetItem {
            origin: Origin {
                board: Some("b".into()),
                ..Default::default()
            },
            ..decoded
        };
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["origin"], serde_json::json!({"board":"b"}));
        assert_eq!(serde_json::from_value::<FleetItem>(json).unwrap(), with);
    }

    #[test]
    fn free_functions_and_privacy_safe_counts() {
        let config = synthetic();
        let mut items = vec![
            item("tmux:dev:0.0", Origin::default()),
            item("tmux:legal:0.0", Origin::default()),
            item(
                "kanban:default:1",
                Origin {
                    project: Some("example-person".into()),
                    ..Default::default()
                },
            ),
        ];
        assert!(allows_item(&config, &items[0]));
        assert!(!allows_item(&config, &items[1]));
        let snapshot = public_snapshot(
            &config,
            SourceSnapshot {
                items: items.clone(),
                ..Default::default()
            },
        );
        assert_eq!(snapshot.items.len(), 1);
        retain_public(&config, &mut items);
        assert_eq!(
            items.len(),
            1,
            "counts taken after filtering exclude private rows"
        );
        assert!(allows_identifier(&config, "nightly"));
        assert!(!allows_identifier(&config, "Legal-sweep"));
    }
}
