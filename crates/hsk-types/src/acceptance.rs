use crate::{ModelRoute, SpecError};
use serde::{Deserialize, Serialize};
use std::{
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

/// Maximum artifact size inspected by deterministic content checks.
pub const ACCEPTANCE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Size-bounded patterns for unreplaced prose templates and generic filler.
pub const PLACEHOLDER_PATTERNS: &[&str] = &[
    r"(?i)(?:\{\s*(?:content of\b|insert\b|placeholder\b|TODO\b|TBD\b|your\b[^{}\n]*\bhere\b)[^{}\n]*\}|<\s*(?:content of\b|insert\b|placeholder\b|TODO\b|TBD\b|your\b[^<>\n]*\bhere\b)[^<>\n]*>|\[\s*(?:content of\b|insert\b|placeholder\b|TODO\b|TBD\b|your\b[^\[\]\n]*\bhere\b)[^\[\]\n]*\])",
    r"(?im)^\s*(?:[-*+]\s+|\d+[.)]\s+)?(?:Key point (?:one|two|three)\b|Lorem ipsum\b)",
];
static PLACEHOLDERS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
    PLACEHOLDER_PATTERNS
        .iter()
        .map(|p| {
            // Constant patterns are compiled and exercised by the table tests.
            regex::RegexBuilder::new(p)
                .size_limit(256 * 1024)
                .build()
                .expect("constant placeholder pattern")
        })
        .collect()
});

/// Detect prose placeholders, excluding fenced/inline code and Markdown links.
pub fn has_placeholders(text: &str) -> bool {
    let mut fence: Option<char> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let marker = trimmed.chars().next();
            if fence == marker {
                fence = None;
            } else if fence.is_none() {
                fence = marker;
            }
            continue;
        }
        if fence.is_some() || line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        // Mask inline code, preserving byte positions for link suffix checks.
        let mut prose = String::new();
        let mut code = false;
        for c in line.chars() {
            if c == '`' {
                code = !code;
                prose.push(' ');
            } else if code {
                prose.extend(std::iter::repeat_n(' ', c.len_utf8()));
            } else {
                prose.push(c);
            }
        }
        for pattern in PLACEHOLDERS.iter() {
            if pattern.find_iter(&prose).any(|m| {
                !(m.as_str().starts_with('[') && prose[m.end()..].starts_with(['(', '[', ':']))
            }) {
                return true;
            }
        }
    }
    false
}

/// A supervisor-run artifact or model acceptance check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcceptCheck {
    /// Require a regular output file.
    FileExists {
        /// Relative jailed path.
        path: PathBuf,
    },
    /// Require a minimum file length in bytes.
    MinBytes {
        /// Relative jailed path.
        path: PathBuf,
        /// Minimum byte count.
        bytes: u64,
    },
    /// Require a size-bounded regular expression match.
    MustMatch {
        /// Relative jailed path.
        path: PathBuf,
        /// Regular expression.
        pattern: String,
    },
    /// Reject a size-bounded regular expression match.
    MustNotMatch {
        /// Relative jailed path.
        path: PathBuf,
        /// Regular expression.
        pattern: String,
    },
    /// Reject unreplaced prose placeholders and generic filler.
    NoPlaceholders {
        /// Relative jailed path.
        path: PathBuf,
    },
    /// Evaluate output against criteria using one exact route.
    Judge {
        /// Exact judge destination.
        route: ModelRoute,
        /// Acceptance criteria.
        criteria: String,
        /// Relative input evidence paths.
        inputs: Vec<PathBuf>,
    },
}
impl AcceptCheck {
    /// Stable kind stored in acceptance.json.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::FileExists { .. } => "file_exists",
            Self::MinBytes { .. } => "min_bytes",
            Self::MustMatch { .. } => "must_match",
            Self::MustNotMatch { .. } => "must_not_match",
            Self::NoPlaceholders { .. } => "no_placeholders",
            Self::Judge { .. } => "judge",
        }
    }
    /// Artifact path for deterministic checks.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::FileExists { path }
            | Self::MinBytes { path, .. }
            | Self::MustMatch { path, .. }
            | Self::MustNotMatch { path, .. }
            | Self::NoPlaceholders { path } => Some(path),
            Self::Judge { .. } => None,
        }
    }
    pub(crate) fn validate(&self) -> Result<(), SpecError> {
        let paths = match self {
            Self::Judge { inputs, .. } => inputs.iter().map(PathBuf::as_path).collect(),
            _ => self.path().into_iter().collect::<Vec<_>>(),
        };
        if paths.into_iter().any(|p| {
            p.is_absolute()
                || p.as_os_str().is_empty()
                || p == Path::new(".")
                || p.to_str().is_none()
                || p.components().any(|c| c == Component::ParentDir)
        }) {
            return Err(SpecError::Json {
                message: "acceptance paths must be relative files without '..'".into(),
            });
        }
        if let Self::Judge { route, .. } = self
            && (route.model.trim().is_empty()
                || matches!(
                    route.model.trim().to_ascii_lowercase().as_str(),
                    "free" | "local" | "paid" | "unknown"
                ))
        {
            return Err(SpecError::InvalidModel {
                id: route.model.clone(),
            });
        }
        Ok(())
    }
}

/// Three-valued acceptance outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceOutcome {
    /// Every applicable check passed.
    #[default]
    Passed,
    /// At least one check rejected the output.
    Failed,
    /// A judge could not determine a verdict.
    Inconclusive,
}
/// Persisted result of one acceptance check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckResult {
    /// Verdict including unavailable judge decisions.
    #[serde(default)]
    pub outcome: AcceptanceOutcome,
    /// Last raw judge reply, clipped to 2,000 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_reply: Option<String>,
    /// Check discriminator.
    pub kind: String,
    /// Whether this check passed.
    pub passed: bool,
    /// Explanations, including read/transport/parse failures.
    pub reasons: Vec<String>,
}
/// Supervisor evidence recorded next to the task result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AcceptanceReport {
    /// Aggregate three-valued verdict.
    #[serde(default)]
    pub outcome: AcceptanceOutcome,
    /// Deterministic verdict, excluding optional judge checks.
    pub passed: bool,
    /// Checks in specification order.
    pub checks: Vec<CheckResult>,
    /// Requested judge route ID, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged_by: Option<String>,
    /// Actual serving model reported by the judge endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn placeholder_table() {
        for text in [
            "{content of notes-a.md}",
            "<content of report>",
            "[content of file]",
            "{insert summary}",
            "<insert here>",
            "[placeholder]",
            "{TODO}",
            "<TBD>",
            "[your answer here]",
            "{your summary goes here}",
            "Key point one from notes-a.md",
            "- Key point two",
            "3. Key point three",
            "Lorem ipsum dolor sit amet",
            "[TODO: complete]",
        ] {
            assert!(has_placeholders(text), "missed {text:?}");
        }
        for text in [
            r#"{"content":"real", "TODO":false}"#,
            "{foo: 1}",
            "[1,2,3]",
            "[TODO](tasks.md)",
            "[placeholder][ref]",
            "[TODO]: tasks.md",
            "<Vec<String>>",
            "x < y && y > z",
            "`{TODO}`",
            "```text\n{TODO}\n```",
            "~~~rust\n[placeholder]\n~~~",
            "    {TODO}",
            "The content of notes is useful.",
            "Your answer here is correct.",
            "The phrase Lorem ipsum is discussed.",
            "let x = [1, 2];",
        ] {
            assert!(!has_placeholders(text), "false positive {text:?}");
        }
    }
}
