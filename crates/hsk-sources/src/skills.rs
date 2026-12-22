//! Skill metadata only; content after the YAML front matter is never read.
use crate::{SourceError, SourceSnapshot, SourcesConfig, util};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

/// Skill reference whose metadata may be attached to a planning request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRef {
    /// Front matter name or parent directory name when front matter is absent.
    pub name: String,
    /// Front matter description, empty when absent.
    pub description: String,
    /// Path to SKILL.md.
    pub path: PathBuf,
}
#[derive(Deserialize, Default)]
struct Front {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}
/// Cached recursive skill catalog; symlink cycles and duplicate roots are deduplicated.
#[derive(Debug, Default)]
pub struct SkillsReader {
    cache: BTreeMap<PathBuf, SkillRef>,
    snapshot: SourceSnapshot<SkillRef>,
}
impl SkillsReader {
    /// Cached skills.
    pub fn items(&self) -> &[SkillRef] {
        &self.snapshot.items
    }
    /// Refresh configured roots, reading only front matter from each SKILL.md.
    pub fn refresh(&mut self, config: &SourcesConfig, now: u64) -> SourceSnapshot<SkillRef> {
        let policy = crate::Visibility::new(config);
        self.cache
            .retain(|p, skill| !policy.is_private_path(p) && !policy.is_private(&skill.name));
        let mut seen = BTreeSet::new();
        let mut files = BTreeSet::new();
        let mut skipped = 0;
        let mut error = None;
        for root in &config.skill_dirs {
            if policy.is_private_path(root) {
                continue;
            }
            if root.is_file() {
                skipped += 1;
                error = Some("invalid skill root directory".into());
                continue;
            }
            if let Err(e) = walk(
                root,
                &mut seen,
                &mut files,
                &mut skipped,
                0,
                &mut 0,
                &policy,
            ) {
                skipped += 1;
                error = Some(e.to_string());
            }
        }
        // A failed subtree may contain cached files that enumeration could not see.
        if skipped == 0 {
            self.cache.retain(|p, _| files.contains(p));
        }
        let mut snapshot = SourceSnapshot {
            fetched_ms: now,
            skipped,
            error,
            ..Default::default()
        };
        for path in files {
            match read_skill(&path) {
                Ok(skill) if !policy.is_private(&skill.name) => {
                    self.cache.insert(path, skill);
                }
                Ok(_) => {
                    self.cache.remove(&path);
                }
                Err(_) => snapshot.skipped += 1,
            }
        }
        snapshot.items = self.cache.values().cloned().collect();
        snapshot
            .items
            .sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
        self.snapshot = snapshot;
        self.snapshot.clone()
    }
}
fn walk(
    path: &Path,
    seen: &mut BTreeSet<PathBuf>,
    files: &mut BTreeSet<PathBuf>,
    skipped: &mut u32,
    depth: usize,
    count: &mut usize,
    policy: &crate::Visibility,
) -> Result<(), SourceError> {
    if policy.is_private_path(path) {
        return Ok(());
    }
    if depth > 6 || *count >= 5000 {
        *skipped += 1;
        return Ok(());
    }
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.is_symlink() {
        return Ok(());
    }
    if !meta.is_dir() && !meta.is_file() {
        *skipped += 1;
        return Ok(());
    }
    if meta.is_file() {
        *count += 1;
    }
    let canonical = match path.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if policy.is_private_path(&canonical) || !seen.insert(canonical.clone()) {
        return Ok(());
    }
    if canonical.is_dir() {
        for p in util::entries(&canonical)? {
            if *count >= 5000 {
                *skipped += 1;
                break;
            }
            if walk(&p, seen, files, skipped, depth + 1, count, policy).is_err() {
                *skipped += 1;
            }
        }
    } else if path.file_name().is_some_and(|n| n == "SKILL.md") {
        files.insert(canonical);
    }
    Ok(())
}
fn read_skill(path: &Path) -> Result<SkillRef, SourceError> {
    if !path.symlink_metadata()?.is_file() {
        return Err(SourceError::Decode("regular skill file"));
    }
    let mut reader = BufReader::new(File::open(path)?.take(65537));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.len() > 65536 {
        return Err(SourceError::TooLarge);
    }
    let mut front = Front::default();
    if line.trim() == "---" {
        let mut yaml = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Err(SourceError::Decode("skill front matter"));
            }
            if matches!(line.trim(), "---" | "...") {
                break;
            }
            yaml.push_str(&line);
            if yaml.len() > 64 * 1024 {
                return Err(SourceError::TooLarge);
            }
        }
        if !yaml.trim().is_empty() {
            front = serde_saphyr::from_str(&yaml)
                .map_err(|_| SourceError::Decode("skill front matter"))?;
        }
    }
    Ok(SkillRef {
        name: front.name.filter(|n| !n.is_empty()).unwrap_or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        }),
        description: front.description.unwrap_or_default(),
        path: path.into(),
    })
}

#[cfg(test)]
mod visibility_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn private_skill_names_paths_and_alias_targets_never_reach_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("skills");
        for (folder, name) in [
            ("legal-fixture", "neutral"),
            ("generic", "Example-Person-fixture"),
            ("public", "review"),
        ] {
            let dir = root.join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: synthetic\n---\n"),
            )
            .unwrap();
        }
        symlink(root.join("legal-fixture"), root.join("visible-alias")).unwrap();
        let mut config = SourcesConfig {
            skill_dirs: vec![root],
            private_prefixes: vec!["example-person".into()],
            ..SourcesConfig::for_home(tmp.path())
        };
        let mut reader = SkillsReader::default();
        let first = reader.refresh(&config, 1);
        assert_eq!(
            first
                .items
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["review"]
        );
        config.private_prefixes.push("review".into());
        assert!(reader.refresh(&config, 2).items.is_empty());
    }
}
