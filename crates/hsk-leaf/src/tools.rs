use crate::jail::{Jail, JailError};
use hsk_llm::ToolDef;
use hsk_types::{TaskSpec, ToolName};
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_MATCHES: usize = 100;
const MAX_ENTRIES: usize = 10_000;
const MARKER: &str = "[truncated]";

#[derive(Debug, thiserror::Error)]
enum ToolError {
    #[error("invalid arguments: {0}")]
    Arguments(#[from] serde_json::Error),
    #[error(transparent)]
    Jail(#[from] JailError),
    #[error("invalid or oversized regex: {0}")]
    Regex(#[from] regex::Error),
}

pub(crate) struct Output {
    pub(crate) ok: bool,
    pub(crate) content: String,
    pub(crate) written: Option<PathBuf>,
}

pub(crate) fn name(tool: &ToolName) -> &'static str {
    match tool {
        ToolName::ReadFile => "read_file",
        ToolName::WriteFile => "write_file",
        ToolName::ListDir => "list_dir",
        ToolName::Search => "search",
    }
}
pub(crate) fn parse_name(value: &str) -> Option<ToolName> {
    match value {
        "read_file" => Some(ToolName::ReadFile),
        "write_file" => Some(ToolName::WriteFile),
        "list_dir" => Some(ToolName::ListDir),
        "search" => Some(ToolName::Search),
        _ => None,
    }
}
pub(crate) fn definitions(spec: &TaskSpec) -> Vec<ToolDef> {
    spec.tools.iter().collect::<BTreeSet<_>>().into_iter().map(|tool| {
        let (description, properties, required) = match tool {
            ToolName::ReadFile => ("Read a UTF-8 file inside the workdir (at most 1 MiB).", json!({"path":{"type":"string"},"max_bytes":{"type":"integer","minimum":0}}), vec!["path"]),
            ToolName::WriteFile => ("Create or replace a UTF-8 file inside the workdir; create missing directories.", json!({"path":{"type":"string"},"content":{"type":"string"}}), vec!["path", "content"]),
            ToolName::ListDir => ("List entries of a directory inside the workdir.", json!({"path":{"type":"string"}}), vec!["path"]),
            ToolName::Search => ("Search text files recursively with a regex (100 matching lines maximum).", json!({"pattern":{"type":"string"},"path":{"type":"string"}}), vec!["pattern"]),
        };
        ToolDef { name: name(tool).into(), description: spec.policy.tool_descriptions.get(tool).cloned().unwrap_or_else(|| description.into()), parameters: json!({"type":"object","properties":properties,"required":required}) }
    }).collect()
}

#[derive(Deserialize)]
struct ReadArgs {
    path: PathBuf,
    max_bytes: Option<u64>,
}
#[derive(Deserialize)]
struct WriteArgs {
    path: PathBuf,
    content: String,
}
#[derive(Deserialize)]
struct ListArgs {
    path: PathBuf,
}
#[derive(Deserialize)]
struct SearchArgs {
    pattern: String,
    path: Option<PathBuf>,
}

// Keep the complete wire content within the byte limit, including the marker.
// Very small limits use a shortened marker; zero retains no bytes.
pub(crate) fn truncate(mut text: String, max: u64) -> String {
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    if text.len() <= max {
        return text;
    }
    if max < MARKER.len() {
        return MARKER[..max].to_owned();
    }
    let mut end = max - MARKER.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(MARKER);
    text
}

fn encode_output(ok: bool, text: &str, max: u64) -> String {
    let encode = |text: &str| {
        if ok {
            json!({"ok":true,"output":text}).to_string()
        } else {
            json!({"ok":false,"error":text}).to_string()
        }
    };
    let complete = encode(text);
    if complete.len() as u64 <= max {
        return complete;
    }
    let minimal = encode(MARKER);
    if minimal.len() as u64 > max {
        // A cap smaller than the envelope cannot hold both JSON and a marker.
        return truncate(minimal, max);
    }
    let prefix = |mut bytes: usize| {
        while !text.is_char_boundary(bytes) {
            bytes -= 1;
        }
        format!("{}{MARKER}", &text[..bytes])
    };
    let mut low = 0;
    let mut high = text.len();
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let candidate = prefix(mid);
        if encode(&candidate).len() as u64 <= max {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    encode(&prefix(low))
}

pub(crate) fn rejection(spec: &TaskSpec, tool: Option<&ToolName>, args: &str) -> Option<String> {
    let Some(tool) = tool else {
        return Some("unknown tool; use one of the offered tools".into());
    };
    if !spec.tools.contains(tool) {
        return Some("tool is not enabled; use one of the offered tools".into());
    }
    let parsed = match tool {
        ToolName::ReadFile => serde_json::from_str::<ReadArgs>(args).map(|_| ()),
        ToolName::WriteFile => serde_json::from_str::<WriteArgs>(args).map(|_| ()),
        ToolName::ListDir => serde_json::from_str::<ListArgs>(args).map(|_| ()),
        ToolName::Search => serde_json::from_str::<SearchArgs>(args).map(|_| ()),
    };
    parsed
        .err()
        .map(|error| format!("invalid arguments: {error}"))
}
pub(crate) fn rejected_output(reason: &str, max: u64) -> String {
    encode_output(false, reason, max)
}

pub(crate) async fn execute(
    jail: &Jail,
    spec: &TaskSpec,
    tool: Option<&ToolName>,
    args: &str,
) -> Output {
    let mut modified = None;
    let result = match tool {
        None => Err("unknown tool; use one of the offered tools".to_owned()),
        Some(tool) if !spec.tools.contains(tool) => {
            Err("tool is not enabled; use one of the offered tools".to_owned())
        }
        Some(tool) => run(jail, tool, args, spec.limits.max_tool_output_bytes)
            .await
            .map_err(|e| {
                if let ToolError::Jail(error) = &e {
                    modified = error.written_path();
                }
                e.to_string()
            }),
    };
    let (ok, value, written) = match result {
        Ok((value, written)) => (true, value, written),
        Err(message) => (false, message, modified),
    };
    Output {
        ok,
        content: encode_output(ok, &value, spec.limits.max_tool_output_bytes),
        written,
    }
}

async fn run(
    jail: &Jail,
    tool: &ToolName,
    args: &str,
    max_output_bytes: u64,
) -> Result<(String, Option<PathBuf>), ToolError> {
    tokio::task::yield_now().await;
    match tool {
        ToolName::ReadFile => {
            let args: ReadArgs = serde_json::from_str(args)?;
            let max = args
                .max_bytes
                .unwrap_or(MAX_FILE_BYTES as u64)
                .min(MAX_FILE_BYTES as u64) as usize;
            let (mut text, truncated) = jail.read(&args.path, max)?;
            if truncated {
                text.push_str(MARKER);
            }
            Ok((text, None))
        }
        ToolName::WriteFile => {
            let args: WriteArgs = serde_json::from_str(args)?;
            let path = jail.write(&args.path, &args.content)?;
            Ok((
                format!("wrote {} bytes to {}", args.content.len(), path.display()),
                Some(path),
            ))
        }
        ToolName::ListDir => {
            let args: ListArgs = serde_json::from_str(args)?;
            let entries = jail.entries(&args.path)?;
            let mut text = entries
                .iter()
                .take(MAX_ENTRIES)
                .map(|p| {
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>()
                .join("\n");
            if entries.len() > MAX_ENTRIES {
                text.push_str(MARKER);
            }
            Ok((text, None))
        }
        ToolName::Search => {
            let args: SearchArgs = serde_json::from_str(args)?;
            let regex = RegexBuilder::new(&args.pattern)
                .size_limit(1024 * 1024)
                .dfa_size_limit(1024 * 1024)
                .build()?;
            let root = jail.canonical_relative(args.path.as_deref().unwrap_or(Path::new(".")))?;
            // Validate the requested root; inaccessible descendants are skipped.
            jail.kind_and_size(&root)?;
            let mut pending = vec![root];
            let mut seen = BTreeSet::new();
            let mut matches = String::new();
            let mut match_count = 0;
            let max = usize::try_from(max_output_bytes).unwrap_or(usize::MAX);
            let mut scanned = 0;
            let mut capped = false;
            'files: while let Some(path) = pending.pop() {
                tokio::task::yield_now().await;
                scanned += 1;
                if scanned > MAX_ENTRIES {
                    capped = true;
                    break;
                }
                let Ok(path) = jail.canonical_relative(&path) else {
                    continue;
                };
                if !seen.insert(path.clone()) {
                    continue;
                }
                let Ok((is_dir, size)) = jail.kind_and_size(&path) else {
                    continue;
                };
                if is_dir {
                    if let Ok(entries) = jail.entries(&path) {
                        let available = MAX_ENTRIES.saturating_sub(scanned + pending.len());
                        capped |= entries.len() > available;
                        pending.extend(entries.into_iter().take(available).rev());
                    }
                    continue;
                }
                if size > MAX_FILE_BYTES as u64 {
                    continue;
                }
                let Ok((text, too_large)) = jail.read(&path, MAX_FILE_BYTES) else {
                    continue;
                };
                if too_large || text.contains('\0') || text.contains('\u{fffd}') {
                    continue;
                }
                // Walk bounded byte slices, including when a single line fills the file.
                // Yield at each boundary so run_task's cancellation/deadline race is polled.
                let mut line_start = 0;
                let mut line_number = 1;
                for (chunk_index, chunk) in text.as_bytes().chunks(64 * 1024).enumerate() {
                    tokio::task::yield_now().await;
                    let offset = chunk_index * 64 * 1024;
                    for (index, byte) in chunk.iter().enumerate() {
                        let end = offset + index;
                        let eof = end + 1 == text.len();
                        if *byte != b'\n' && !eof {
                            continue;
                        }
                        let line_end = if *byte == b'\n' { end } else { end + 1 };
                        let line = &text[line_start..line_end];
                        let line = if *byte == b'\n' {
                            line.strip_suffix('\r').unwrap_or(line)
                        } else {
                            line
                        };
                        if regex.is_match(line) {
                            let mut end = line.len().min(512);
                            while !line.is_char_boundary(end) {
                                end -= 1;
                            }
                            let clipped = if end < line.len() {
                                truncate(format!("{}{}", &line[..end], MARKER), 512)
                            } else {
                                line.to_owned()
                            };
                            let entry = format!("{}:{}:{}\n", path.display(), line_number, clipped);
                            let available = max.saturating_sub(matches.len());
                            if entry.len() > available {
                                matches.push_str(&truncate(entry, available as u64));
                                capped = true;
                                break 'files;
                            }
                            matches.push_str(&entry);
                            match_count += 1;
                            if match_count >= MAX_MATCHES || matches.len() >= max {
                                capped = true;
                                break 'files;
                            }
                        }
                        line_start = end + 1;
                        line_number += 1;
                    }
                }
            }
            if capped {
                matches.push_str(MARKER);
            } else if matches.ends_with('\n') {
                matches.pop();
            }
            Ok((truncate(matches, max_output_bytes), None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn search_clips_matched_lines_before_collecting() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("long"),
            format!("{}needle", "é".repeat(30_000)),
        )
        .unwrap();
        let jail = Jail::new(root.path()).unwrap();
        let (output, _) = run(&jail, &ToolName::Search, r#"{"pattern":"needle"}"#, 65536)
            .await
            .unwrap();
        assert!(output.len() < 600, "collected {} bytes", output.len());
        assert!(output.starts_with("long:1:"));
    }

    #[tokio::test]
    async fn search_bounds_collection_and_yields_within_a_single_long_line() {
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("long"), "a".repeat(MAX_FILE_BYTES)).unwrap();
        let jail = Jail::new(root.path()).unwrap();
        let mut search = Box::pin(run(&jail, &ToolName::Search, r#"{"pattern":"a"}"#, 100));
        let mut context = Context::from_waker(Waker::noop());
        let mut yields = 0;
        let output = loop {
            match search.as_mut().poll(&mut context) {
                Poll::Pending => yields += 1,
                Poll::Ready(output) => break output.unwrap().0,
            }
        };
        assert!(yields >= 16, "only {yields} cancellation checkpoints");
        assert!(output.len() <= 100);
        assert!(output.ends_with(MARKER));
    }

    #[test]
    fn truncation_is_utf8_safe_and_bounded() {
        for max in 0..50 {
            let text = truncate("é".repeat(100), max);
            assert!(text.len() as u64 <= max);
        }
        assert!(truncate("a".repeat(100), 32).ends_with(MARKER));
    }

    #[test]
    fn wire_truncation_preserves_json_and_error_status_when_envelope_fits() {
        for ok in [true, false] {
            for text in ["é".repeat(100), "\n\"\\".repeat(100), "\0".repeat(8)] {
                for max in 0..100 {
                    let output = encode_output(ok, &text, max);
                    assert!(output.len() as u64 <= max);
                    if max >= 40 {
                        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
                        assert_eq!(value["ok"], ok);
                        if output.contains(MARKER) {
                            assert!(
                                value[if ok { "output" } else { "error" }]
                                    .as_str()
                                    .unwrap()
                                    .ends_with(MARKER)
                            );
                        }
                    }
                }
            }
        }
    }

    fn spec(root: &Path) -> TaskSpec {
        serde_json::from_value(json!({
            "id":"tools", "prompt":"test", "workdir":root,
            "policy":{"name":"test","system_prompt":"test"},
            "route":{"base_url":"http://127.0.0.1:1/v1","model":"unused"},
            "limits":{}, "tools":["read_file","write_file","list_dir","search"]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn tools_return_actionable_errors_and_correct_content() {
        let root = tempfile::tempdir().unwrap();
        let jail = Jail::new(root.path()).unwrap();
        let mut spec = spec(root.path());
        for (tool, args, message) in [
            (None, "{}", "unknown tool"),
            (Some(ToolName::ReadFile), "{", "invalid arguments"),
            (Some(ToolName::ReadFile), "{}", "missing field"),
            (
                Some(ToolName::ReadFile),
                r#"{"path":"../escape"}"#,
                "inside the workdir",
            ),
        ] {
            let output = execute(&jail, &spec, tool.as_ref(), args).await;
            assert!(!output.ok);
            let value: serde_json::Value = serde_json::from_str(&output.content).unwrap();
            assert_eq!(value["ok"], false);
            assert!(value["error"].as_str().unwrap().contains(message));
        }
        spec.tools = vec![ToolName::ReadFile];
        let output = execute(
            &jail,
            &spec,
            Some(&ToolName::WriteFile),
            r#"{"path":"blocked","content":"no"}"#,
        )
        .await;
        assert!(!output.ok);
        assert!(output.content.contains("not enabled"));
        assert!(!root.path().join("blocked").exists());
        jail.write(Path::new("text"), "hello world").unwrap();
        let (text, _) = run(
            &jail,
            &ToolName::ReadFile,
            r#"{"path":"text","max_bytes":5}"#,
            65536,
        )
        .await
        .unwrap();
        assert_eq!(text, "hello[truncated]");
        let (entries, _) = run(&jail, &ToolName::ListDir, r#"{"path":"."}"#, 65536)
            .await
            .unwrap();
        assert_eq!(entries, "text");
        spec.limits.max_tool_output_bytes = 40;
        let output = execute(
            &jail,
            &spec,
            Some(&ToolName::ReadFile),
            r#"{"path":"text"}"#,
        )
        .await;
        assert!(output.content.len() <= 40);
    }

    #[tokio::test]
    async fn search_caps_matches_skips_binary_and_large_files_and_rejects_regex() {
        let root = tempfile::tempdir().unwrap();
        let jail = Jail::new(root.path()).unwrap();
        jail.write(Path::new("text"), "needle\n".repeat(150).as_str())
            .unwrap();
        std::fs::write(root.path().join("binary"), b"needle\0").unwrap();
        std::fs::write(root.path().join("invalid-utf8"), b"needle\xff").unwrap();
        std::fs::write(root.path().join("large"), "needle".repeat(MAX_FILE_BYTES)).unwrap();
        let (output, _) = run(&jail, &ToolName::Search, r#"{"pattern":"^needle$"}"#, 65536)
            .await
            .unwrap();
        assert_eq!(output.lines().count(), 101);
        assert!(output.starts_with("text:1:needle"));
        assert!(output.ends_with(MARKER));
        assert!(!output.contains("binary"));
        assert!(!output.contains("large"));
        for pattern in ["[", "a{10000000}"] {
            assert!(
                run(
                    &jail,
                    &ToolName::Search,
                    &json!({"pattern":pattern}).to_string(),
                    65536
                )
                .await
                .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn search_does_not_follow_escape_links_or_recurse_forever() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "needle").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(root.path(), root.path().join("cycle")).unwrap();
        let jail = Jail::new(root.path()).unwrap();
        jail.write(Path::new("inside"), "needle").unwrap();
        let (output, _) = run(&jail, &ToolName::Search, r#"{"pattern":"needle"}"#, 65536)
            .await
            .unwrap();
        assert_eq!(output, "inside:1:needle");
        assert!(
            run(
                &jail,
                &ToolName::Search,
                r#"{"pattern":"needle","path":"outside"}"#,
                65536
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn only_enabled_tools_are_offered_with_policy_overrides() {
        let mut spec = spec(Path::new("/tmp"));
        spec.tools = vec![ToolName::ReadFile, ToolName::ReadFile];
        spec.policy
            .tool_descriptions
            .insert(ToolName::ReadFile, "custom read instruction".into());
        let definitions = definitions(&spec);
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].name, "read_file");
        assert_eq!(definitions[0].description, "custom read instruction");
        assert_eq!(definitions[0].parameters["required"], json!(["path"]));
    }
}
