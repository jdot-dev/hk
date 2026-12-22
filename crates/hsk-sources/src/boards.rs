//! Board names only; enumeration never requests a board's cards. Private names are omitted.
use crate::{CommandRunner, SourceSnapshot, SourcesConfig, backend::checked_run};

/// Cached board catalog fetched through an injected, bounded command runner.
#[derive(Debug, Default)]
pub struct BoardsReader {
    snapshot: SourceSnapshot<String>,
}
impl BoardsReader {
    /// Enumerate names, retaining the last catalog on command failure.
    pub fn refresh(
        &mut self,
        runner: &dyn CommandRunner,
        config: &SourcesConfig,
        now: u64,
    ) -> SourceSnapshot<String> {
        let visibility = crate::visibility::Visibility::new(config);
        match checked_run(
            runner,
            &config.hermes_program,
            &["kanban", "boards", "list"],
            config.kanban_timeout_secs,
        ) {
            Ok(bytes) => {
                // Private names never enter the catalog; explicitly excluded ones stay listed so
                // the picker can show them as excluded.
                self.snapshot = SourceSnapshot {
                    items: parse_names(&String::from_utf8_lossy(&bytes))
                        .into_iter()
                        .filter(|name| !visibility.is_private(name))
                        .collect(),
                    fetched_ms: now,
                    ..Default::default()
                }
            }
            Err(error) => {
                self.snapshot.failed(error, now);
                self.snapshot
                    .items
                    .retain(|name| !visibility.is_private(name));
            }
        }
        self.snapshot.clone()
    }
}
/// Parse plain, bulleted or table rows, ignoring headings, status text and duplicates.
pub fn parse_names(text: &str) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for line in text.lines() {
        // Strip ANSI SGR sequences before looking at the first table/bullet cell.
        let mut plain = String::new();
        let mut escape = false;
        for c in line.chars() {
            if c == '\u{1b}' {
                escape = true;
            } else if escape {
                if c.is_ascii_alphabetic() {
                    escape = false;
                }
            } else {
                plain.push(c);
            }
        }
        let line = plain
            .trim()
            .trim_start_matches(['│', '|', '*', '•', '-'])
            .trim();
        let Some(name) = line.split_whitespace().next() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if [
            "name", "board", "boards", "kanban", "no", "total", "warning", "error", "info",
            "debug", "loading", "starting",
        ]
        .contains(&lower.as_str())
            || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
        {
            continue;
        }
        // Extra columns must look like counts, table separators or parenthetical annotations.
        let tail = line[name.len()..].trim();
        if !tail.is_empty()
            && !tail.starts_with(['(', '[', '│', '|'])
            && !tail.starts_with(|c: char| c.is_ascii_digit())
        {
            continue;
        }
        names.insert(name.to_owned());
    }
    names.into_iter().collect()
}
