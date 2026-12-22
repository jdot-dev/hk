//! Read-only OMH runtime DAGs and their node states.
use crate::{
    FleetItem, ItemState, SourceError, SourceKind, SourceSnapshot, SourcesConfig, util,
    visibility::{Origin, Visibility, nonempty},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// Cached DAG and child-node rows, keyed by their source file.
#[derive(Debug, Default)]
pub struct OmhDagReader {
    cache: BTreeMap<PathBuf, Vec<FleetItem>>,
    snapshot: SourceSnapshot,
}
impl OmhDagReader {
    /// Last observed DAG rows.
    pub fn items(&self) -> &[FleetItem] {
        &self.snapshot.items
    }
    /// Scan profiles/*/omh/runtime/dag/*/*.json without executing OMH.
    pub fn refresh(&mut self, config: &SourcesConfig, now: u64) -> SourceSnapshot {
        match self.read(config, now) {
            Ok(s) => self.snapshot = s,
            Err(e) => {
                self.snapshot.failed(e, now);
                Visibility::new(config).retain(&mut self.snapshot.items);
            }
        }
        self.snapshot.clone()
    }
    fn read(&mut self, config: &SourcesConfig, now: u64) -> Result<SourceSnapshot, SourceError> {
        let visibility = Visibility::new(config);
        // Private profile, DAG directory and file names are skipped before any read and are
        // never counted, so neither rows nor counts reveal them.
        fn name(p: &Path) -> String {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        }
        let mut files = vec![];
        let mut unavailable = vec![];
        let mut skipped = 0;
        for profile in util::entries(&config.hermes_home.join("profiles"))? {
            if !visibility.allows_profile(&name(&profile)) {
                continue;
            }
            if !profile.is_dir() {
                skipped += 1;
                continue;
            }
            let root = profile.join("omh/runtime/dag");
            let dirs = match util::entries(&root) {
                Ok(dirs) => dirs,
                Err(_) => {
                    skipped += 1;
                    unavailable.push(root);
                    continue;
                }
            };
            for dir in dirs {
                if visibility.is_private(&name(&dir)) {
                    continue;
                }
                if !dir.is_dir() {
                    skipped += 1;
                    continue;
                }
                let entries = match util::entries(&dir) {
                    Ok(entries) => entries,
                    Err(_) => {
                        skipped += 1;
                        unavailable.push(dir);
                        continue;
                    }
                };
                for file in entries {
                    if file.extension().is_some_and(|e| e == "json")
                        && !file
                            .file_stem()
                            .is_some_and(|s| visibility.is_private(&s.to_string_lossy()))
                    {
                        files.push(file);
                    }
                }
            }
        }
        self.cache
            .retain(|p, _| files.contains(p) || unavailable.iter().any(|root| p.starts_with(root)));
        let mut result = SourceSnapshot {
            fetched_ms: now,
            skipped,
            ..Default::default()
        };
        for file in files {
            match fs::read(&file)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| parse_dag(&file, &v, origin(config, &file, &v), &visibility))
            {
                // A DAG whose recorded origin is private is dropped, uncounted.
                Some((items, _)) if items.first().is_none_or(|d| !visibility.allows_item(d)) => {
                    self.cache.remove(&file);
                }
                Some((items, skipped)) => {
                    result.skipped += skipped;
                    self.cache.insert(file, items);
                }
                None => result.skipped += 1,
            }
        }
        result.items = self
            .cache
            .values()
            .flatten()
            .filter(|i| visibility.allows_item(i))
            .cloned()
            .collect();
        Ok(result)
    }
}
/// Structured origin of a DAG file: the profile directory it was found in, its location beneath
/// that profile's DAG root, and explicit `profile`, `project`, `workspace`, `cwd` and `session_id`
/// fields when the document records them.
fn origin(config: &SourcesConfig, path: &Path, v: &Value) -> Origin {
    let scan_profile = path
        .strip_prefix(config.hermes_home.join("profiles"))
        .ok()
        .and_then(|relative| relative.components().next())
        .map(|c| c.as_os_str().to_string_lossy().into_owned());
    let location = path
        .parent()
        .and_then(Path::file_name)
        .zip(path.file_stem())
        .map(|(dir, stem)| format!("{}/{}", dir.to_string_lossy(), stem.to_string_lossy()));
    let field = |key: &str| v.get(key).and_then(Value::as_str).and_then(nonempty);
    Origin {
        profile: field("profile").or_else(|| field("profile_name")),
        owner: field("owner").or_else(|| field("tenant")),
        scan_profile,
        project: field("project"),
        workspace: field("workspace").or_else(|| field("cwd")),
        session: field("session_id"),
        path: location,
        ..Default::default()
    }
}
fn parse_dag(
    path: &Path,
    v: &Value,
    origin: Origin,
    visibility: &Visibility,
) -> Option<(Vec<FleetItem>, u32)> {
    if !visibility.allows_record(v) {
        return Some((vec![], 0));
    }
    let nodes: Vec<(&str, &Value)> = match v.get("nodes")? {
        Value::Array(a) => a.iter().map(|v| ("", v)).collect(),
        Value::Object(m) => m.iter().map(|(id, v)| (id.as_str(), v)).collect(),
        _ => return None,
    };
    let key = format!("omh_dag:{}", path.display());
    let title = v["name"]
        .as_str()
        .or_else(|| path.file_stem().and_then(|s| s.to_str()))
        .unwrap_or("DAG");
    let mut dag = util::row(key.clone(), SourceKind::OmhDag, title.into());
    dag.origin = origin;
    dag.detail = util::line(&util::string(v, "goal"));
    dag.updated_ms = util::timestamp(&v["updated_at"]);
    let cancelled = v
        .get("cancelled_at")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
    let mut rows = BTreeMap::new();
    let mut skipped = 0;
    for (fallback, node) in nodes {
        let id = node["id"].as_str().unwrap_or(fallback);
        if visibility.is_private(id) || !visibility.allows_record(node) {
            continue;
        }
        if !node.is_object() || id.is_empty() || rows.contains_key(id) {
            skipped += 1;
            continue;
        }
        let mut item = util::row(
            format!("{key}:node:{id}"),
            SourceKind::OmhDag,
            node["label"].as_str().unwrap_or(id).into(),
        );
        item.parent = Some(key.clone());
        item.origin = dag.origin.clone();
        item.detail = util::line(&util::string(node, "category"));
        item.updated_ms = util::timestamp(&node["updated_at"]).max(dag.updated_ms);
        let attempt = node["attempts"].as_array().and_then(|a| a.last());
        item.state = node_state(node);
        if item.state == ItemState::Unknown {
            item.detail = util::line(&format!(
                "{} outcome: {}",
                item.detail,
                attempt
                    .map(|a| a["outcome"].to_string())
                    .unwrap_or_else(|| "missing".into())
            ));
        }
        rows.insert(id.to_owned(), item);
    }
    for item in rows.values_mut() {
        if cancelled && !matches!(item.state, ItemState::Done | ItemState::Failed) {
            item.state = ItemState::Cancelled;
        }
        if item.state == ItemState::Blocked {
            item.attention = Some("blocked on dependency or attempt".into());
        }
    }
    dag.state = if cancelled {
        ItemState::Cancelled
    } else if rows.is_empty() {
        ItemState::Unknown
    } else if rows.values().all(|r| r.state == ItemState::Done) {
        ItemState::Done
    } else {
        [
            ItemState::Failed,
            ItemState::NeedsYou,
            ItemState::Running,
            ItemState::Blocked,
            ItemState::Waiting,
            ItemState::Unknown,
            ItemState::Cancelled,
            ItemState::Idle,
        ]
        .into_iter()
        .find(|s| rows.values().any(|r| r.state == *s))
        .unwrap_or(ItemState::Unknown)
    };
    if dag.state == ItemState::Blocked {
        dag.attention = Some("blocked DAG".into());
    }
    let mut items = vec![dag];
    items.extend(rows.into_values());
    Some((items, skipped))
}

/// Interpret the last attempt, retaining unknown outcomes for diagnosis by the caller.
pub fn node_state(node: &Value) -> ItemState {
    let Some(attempt) = node["attempts"].as_array().and_then(|a| a.last()) else {
        return ItemState::Waiting;
    };
    match attempt["outcome"].as_str() {
        Some("done" | "ok" | "success" | "accepted" | "completed") => ItemState::Done,
        Some("failed" | "error") => ItemState::Failed,
        Some("cancelled") => ItemState::Cancelled,
        None if attempt.is_object() && attempt["outcome"].is_null() => ItemState::Running,
        _ => ItemState::Unknown,
    }
}
