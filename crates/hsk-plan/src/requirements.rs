//! User-visible requirements carried by generated prompts, including edited Compose drafts.
use super::{DagDraft, default_acceptance, output_file};
use hsk_types::AcceptCheck;
use regex::Regex;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::LazyLock,
};

/// Validate coverage across workers without appending the full goal or input list to any worker.
pub(super) fn check_inputs<'a>(
    inputs: &[PathBuf],
    prompts: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
    let prompts: Vec<_> = prompts.into_iter().collect();
    let missing = inputs
        .iter()
        .filter_map(|p| p.to_str())
        .filter(|name| !prompts.iter().any(|p| names_input(p, name)))
        .count();
    if missing == 0 {
        Ok(())
    } else {
        Err(format!(
            "Worker prompts omit {missing} named project file(s). Assign each input to the worker that needs it and note any exclusions."
        ))
    }
}

fn names_input(prompt: &str, name: &str) -> bool {
    let path_char = |c: char| c.is_alphanumeric() || "_-/".contains(c);
    prompt.match_indices(name).any(|(pos, _)| {
        let left = prompt[..pos].strip_suffix("./").unwrap_or(&prompt[..pos]);
        let right = &prompt[pos + name.len()..];
        !left.ends_with(path_char)
            && !left.ends_with('.')
            && !right.starts_with(path_char)
            && !right
                .strip_prefix('.')
                .is_some_and(|s| s.starts_with(path_char))
    })
}

// These constant patterns are compiled by the integration tests.
static INDEPENDENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:independent|separate|standalone) (?:outputs|deliverables|files|reports|answers|summaries|documents)\b|\b(?:no|without a) (?:final )?synthesis\b")
        .expect("constant independent outputs pattern")
});
static SINGLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:one|single|combined|consolidated) (?:final )?(?:answer|result|report|recommendation|decision|summary|deliverable)\b")
        .expect("constant single output pattern")
});

/// Applied only to newly generated, already acyclic graphs. Caller-edited graphs may have many sinks.
pub(super) fn prepare_plan(draft: &mut DagDraft, goal: &str) -> Result<(), String> {
    let single = SINGLE.is_match(goal)
        || goal
            .lines()
            .any(|l| l.trim().to_ascii_lowercase().starts_with("decision:"));
    if !single && INDEPENDENT.is_match(goal) {
        return Ok(());
    }
    // In a finite DAG every path reaches a sink. A sole sink receives all
    // branches, even when a planner listed the nodes out of execution order.
    let used: BTreeSet<_> = draft
        .nodes
        .iter()
        .flat_map(|n| n.depends_on.iter().map(String::as_str))
        .collect();
    let tips: Vec<_> = draft
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (!used.contains(n.id.as_str())).then_some(i))
        .collect();
    let Some((&last, missing)) = tips.split_last() else {
        return Ok(());
    };
    if !missing.is_empty() {
        if draft.nodes.len() == 2 && !single {
            return Ok(()); // Legacy two-task plans may be unrelated.
        }
        let missing: Vec<_> = missing
            .iter()
            .map(|&i| draft.nodes[i].id.as_str())
            .collect();
        return Err(format!(
            "Final task {:?} must depend directly or transitively on every branch. Missing: {}",
            draft.nodes[last].id,
            missing.join(", ")
        ));
    }
    let answer = &mut draft.nodes[last];
    let path = answer
        .output_file
        .clone()
        .or_else(|| output_file(&answer.prompt));
    prepare_answer(&mut answer.prompt, path.as_deref(), goal)
}

fn markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

/// Return the short, explicitly named headings recognized in visible worker text.
pub fn required_sections(text: &str) -> Vec<&str> {
    let mut names: Vec<&str> = vec![];
    for name in section_items(text).filter(|n| hsk_types::valid_heading(n)) {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            names.push(name);
            if names.len() == 8 {
                break;
            }
        }
    }
    names
}

fn section_items(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter_map(|line| line.trim().split_once(':'))
        .filter(|(label, _)| label.eq_ignore_ascii_case("Required sections"))
        .flat_map(|(_, list)| list.trim_end_matches('.').split(',').map(str::trim))
}

pub(super) fn validate_sections(text: &str) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for name in section_items(text) {
        if !hsk_types::valid_heading(name) {
            return Err(
                "Use comma-separated section names of 1 to 64 bytes, such as Findings, Rollback."
                    .into(),
            );
        }
        seen.insert(name.to_ascii_lowercase());
        if seen.len() > 8 {
            return Err("Use at most eight required Markdown sections.".into());
        }
    }
    Ok(())
}

static ONE_DECISION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:one|single) (?:final )?decision\b").expect("constant decision pattern")
});

static REPORT_ITEMS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)(?:(?:^|[.,;!?]|\b(?:and|also|please)\b)[ \t]*(?:include|add|provide|list|give) |(?:\band|\bwith|,) )(?:a |the )?(rollback (?:steps?|plan|section)|next steps|open questions)\b")
        .expect("constant report items pattern")
});

/// Keep requirements in the editable task itself. No caller-selected route receives the
/// entire planning conversation or the private goal from SpecDefaults.
pub(super) fn prepare_answer(
    prompt: &mut String,
    path: Option<&Path>,
    intent: &str,
) -> Result<(), String> {
    validate_sections(intent)?;
    // Carry only deliberately labeled worker instructions. The rest of the
    // planning conversation and the judge's private criteria stay separate.
    for line in intent.lines().map(str::trim) {
        if let Some((key, value)) = line.split_once(':')
            && (key.eq_ignore_ascii_case("Decision") || key.eq_ignore_ascii_case("Constraints"))
            && !value.trim().is_empty()
            && !prompt.lines().any(|p| p.trim() == line)
        {
            if line.len() > 1024 {
                return Err("Keep each Decision or Constraints line within 1024 bytes.".into());
            }
            let before_limits = prompt.find("\n## Limits").unwrap_or(prompt.len());
            prompt.insert_str(before_limits, &format!("\n\n{line}\n"));
        }
    }
    let mut requested = required_sections(intent);
    if ONE_DECISION.is_match(intent) {
        // The goal may contain private planning notes. Carry the requested action,
        // without forwarding the raw conversation to a different model.
        let before_limits = prompt.find("\n## Limits").unwrap_or(prompt.len());
        prompt.insert_str(before_limits, "\n\nCompare the supplied evidence. State one decision, cite the facts that support it and identify any unresolved conflicts.\n");
        if requested.is_empty() && path.is_some_and(markdown) {
            requested.push("Decision");
        }
    }
    let present = required_sections(prompt);
    for item in REPORT_ITEMS.captures_iter(intent) {
        let name = match item[1].to_ascii_lowercase().as_str() {
            "next steps" => "Next steps",
            "open questions" => "Open questions",
            _ => "Rollback",
        };
        if !requested
            .iter()
            .chain(&present)
            .any(|s| s.eq_ignore_ascii_case(name) || s.eq_ignore_ascii_case(&item[1]))
        {
            requested.push(name);
        }
    }
    if path.is_none() && !requested.is_empty() {
        return Err(
            "Name the concrete deliverable under Output file and describe the requested work"
                .into(),
        );
    }
    if !path.is_some_and(markdown) {
        if !required_sections(intent).is_empty() {
            return Err("Use a Markdown deliverable for Required sections.".into());
        }
        if !requested.is_empty() {
            prompt.push_str(&format!(
                "\nAddress {} in your final response. Preserve the file format.",
                requested.join(", ")
            ));
        }
        return Ok(());
    }
    requested.retain(|s| !present.iter().any(|p| p.eq_ignore_ascii_case(s)));
    if !requested.is_empty() {
        if requested.len() + present.len() > 8 {
            return Err("Use at most eight required Markdown sections.".into());
        }
        let before_limits = prompt.find("\n## Limits").unwrap_or(prompt.len());
        prompt.insert_str(before_limits, &format!(
            "\n\nRequired sections: {}\nUse these Markdown headings. Begin each section with a specific finding or action in at least three words.\n",
            requested.join(", ")
        ));
    }
    Ok(())
}

/// Build checks for a named artifact and literal required Markdown sections in visible worker text.
/// A standalone `Required sections: Findings, Rollback` line can name up to eight short headings.
pub fn prompt_acceptance(prompt: &str, path: Option<&Path>) -> Vec<AcceptCheck> {
    let mut checks = default_acceptance(path);
    if let Some(path) = path.filter(|p| markdown(p)) {
        for name in required_sections(prompt) {
            checks.push(AcceptCheck::MarkdownSection {
                path: path.into(),
                heading: name.into(),
            });
        }
    }
    checks
}
