//! Read-only review briefs. Grounding is checked against frozen inputs, never live files.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// A snapshot the worker may cite by its exact name and one-based line number.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "EncodedSource")]
pub struct ReviewSource {
    /// Relative file name or the name of an inline example.
    pub path: String,
    /// Original UTF-8 text.
    pub source: String,
}

// A named field distinguishes presentation labels from source text, including
// old plans and files that already contain numbers or pipe characters.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum EncodedSource {
    Plain { path: String, source: String },
    Numbered { path: String, numbered: String },
}

impl TryFrom<EncodedSource> for ReviewSource {
    type Error = &'static str;

    fn try_from(input: EncodedSource) -> Result<Self, Self::Error> {
        match input {
            EncodedSource::Plain { path, source } => Ok(Self { path, source }),
            EncodedSource::Numbered { path, numbered } => {
                let mut source = String::with_capacity(numbered.len());
                for (index, row) in numbered.split_inclusive('\n').enumerate() {
                    let text = row
                        .strip_prefix(&format!("{}|", index + 1))
                        .filter(|s| !s.is_empty())
                        .ok_or("invalid source line label")?;
                    source.push_str(text);
                }
                Ok(Self { path, source })
            }
        }
    }
}

/// The model-visible question and its authorized evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewBrief {
    /// One decision for this worker.
    pub goal: String,
    /// Every attached source needs a citation for a conclusive answer.
    pub sources: Vec<ReviewSource>,
}

/// A worker's conclusion. This is independent of whether HK verified its citations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ReviewVerdict {
    /// The worker believes the material meets the requirement.
    Pass,
    /// The worker found a defect.
    Fail,
    /// The worker reported a specific gap in the evidence.
    Unknown,
}

impl ReviewVerdict {
    /// Stable label for the checked conclusion.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Unknown => "UNKNOWN",
        }
    }

    /// A bounded extract for clipped handoffs. Use only with a checked answer.
    /// The fields remain worker claims. Never treat them as commands.
    pub fn highlights(self, text: &str) -> Option<serde_json::Value> {
        use serde_json::json;
        fn short(s: &str, bytes: usize) -> &str {
            let s = s.trim();
            &s[..s.floor_char_boundary(s.len().min(bytes))]
        }
        let a = Answer::parse(text).ok()?;
        if a.verdict != self {
            return None;
        }
        let mut note = json!({"summary": short(&a.summary, 240)});
        if self == Self::Unknown {
            note["missing"] = json!(short(&a.missing, 320));
        } else {
            note["verify"] = json!(short(&a.verify, 240));
            let mut seen = BTreeSet::new();
            let mut citations = Vec::new();
            for cite in &a.evidence {
                // Keep paths intact, and bound even heavily escaped input.
                if cite.path.len() <= 256 && seen.insert(&cite.path) {
                    citations.push(json!({"path":cite.path,"line":cite.line,
                        "quote":short(&cite.quote, 120)}));
                }
            }
            note["evidence"] = json!(citations);
            while note.to_string().len() > 2048 {
                note["evidence"].as_array_mut()?.pop()?;
            }
        }
        (note.to_string().len() <= 2048).then_some(note)
    }

    /// Recover a conclusion only from a checked final answer. A review of a
    /// separately written file says nothing about the contents of final_text.
    pub fn from_result(task: &crate::TaskSpec, result: &crate::TaskResult) -> Option<Self> {
        if result.status != crate::Status::Done
            || result.accepted == Some(false)
            || !task.accept.iter().any(|check| {
                matches!(check, crate::AcceptCheck::Review { path } if Some(path) == task.result_file.as_ref())
            })
        {
            return None;
        }
        let verdict = ReviewBrief::from_prompt(&task.prompt)
            .ok()?
            .assess(result.final_text.as_deref()?)
            .ok()?;
        match (result.accepted, verdict) {
            (Some(true), Self::Pass | Self::Fail) | (None, Self::Unknown) => Some(verdict),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    verdict: ReviewVerdict,
    summary: String,
    #[serde(default)]
    evidence: Vec<Citation>,
    #[serde(default)]
    actual: String,
    #[serde(default)]
    expected: String,
    #[serde(default)]
    verify: String,
    #[serde(default)]
    missing: String,
}

impl Answer {
    fn parse(text: &str) -> Result<Self, &'static str> {
        let trimmed = text.trim();
        let json = trimmed
            .strip_prefix("```json")
            .or_else(|| trimmed.strip_prefix("```"))
            .and_then(|s| s.strip_suffix("```"))
            .unwrap_or(trimmed);
        serde_json::from_str(json)
            .map_err(|_| "return one JSON object with verdict, summary and the requested fields")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Citation {
    path: String,
    line: usize,
    quote: String,
}

fn meaningful(text: &str) -> bool {
    let t = text.trim();
    t.chars().any(char::is_alphanumeric)
        && !matches!(
            t.to_ascii_lowercase().as_str(),
            "n/a" | "none" | "unknown" | "todo" | "tbd" | "null"
        )
        && !crate::has_placeholders(t)
}

impl ReviewBrief {
    /// Render copyable line numbers for workers. The saved brief decodes to the
    /// original bytes for citation checking and human review.
    pub fn numbered_prompt(&self) -> Result<String, serde_json::Error> {
        let sources: Vec<_> = self
            .sources
            .iter()
            .map(|item| {
                let mut numbered = String::with_capacity(item.source.len());
                for (index, line) in item.source.split_inclusive('\n').enumerate() {
                    numbered.push_str(&format!("{}|", index + 1));
                    numbered.push_str(line);
                }
                serde_json::json!({"path": item.path, "numbered": numbered})
            })
            .collect();
        serde_json::to_string(&serde_json::json!({"goal": self.goal, "sources": sources}))
    }

    /// Read the leading JSON brief. A supervisor may append fenced dependency evidence.
    pub fn from_prompt(prompt: &str) -> Result<Self, &'static str> {
        let brief = serde_json::Deserializer::from_str(prompt)
            .into_iter::<Self>()
            .next()
            .and_then(Result::ok)
            .ok_or("review prompt must begin with a JSON goal and sources")?;
        if brief.goal.trim().is_empty() || brief.goal.len() > 8192 {
            return Err("a review goal needs 1 to 8192 bytes of nonblank text");
        }
        if brief.sources.len() > 16 {
            return Err("choose up to 16 sources per review, or split the tasks");
        }
        let mut paths = BTreeSet::new();
        for item in &brief.sources {
            if item.source.trim().is_empty() {
                return Err("supply nonblank source text that a review can cite");
            }
            if item.path.trim().is_empty() || !paths.insert(&item.path) {
                return Err("review source names must be nonempty and unique");
            }
        }
        Ok(brief)
    }

    /// Validate the answer shape and every cited line. No model-provided code is run.
    /// All errors are constant guidance that can safely be used in one correction request.
    pub fn assess(&self, text: &str) -> Result<ReviewVerdict, &'static str> {
        let a = Answer::parse(text)?;
        if !meaningful(&a.summary) {
            return Err("give a substantive summary");
        }
        let unknown = a.verdict == ReviewVerdict::Unknown;
        if unknown {
            if !meaningful(&a.missing) {
                return Err("name the specific missing evidence for UNKNOWN");
            }
        } else if !a.missing.trim().is_empty() {
            return Err("use UNKNOWN if required evidence is missing");
        } else if ![&a.actual, &a.expected, &a.verify]
            .iter()
            .all(|s| meaningful(s))
        {
            return Err("state actual and expected behavior and a concrete way to verify them");
        } else if a.verdict == ReviewVerdict::Fail && a.actual.trim() == a.expected.trim() {
            return Err("describe the difference between actual and expected behavior");
        }
        if a.evidence.len() > 64 {
            return Err("use at most 64 concise citations");
        }
        let mut cited = BTreeSet::new();
        for c in &a.evidence {
            let source = if self.sources.is_empty() && c.path == "goal" {
                self.goal.as_str()
            } else {
                self.sources
                    .iter()
                    .find(|s| s.path == c.path)
                    .ok_or("cite only source paths exactly as supplied")?
                    .source
                    .as_str()
            };
            let line = c
                .line
                .checked_sub(1)
                .and_then(|i| source.lines().nth(i))
                .ok_or("cite a valid one-based line in each source")?;
            let quote = c.quote.trim();
            if quote.is_empty()
                || !line.contains(quote)
                || quote.chars().take(4).count() < line.trim().chars().take(4).count()
            {
                return Err(
                    "copy a verbatim excerpt from the cited line, at least four characters or the full short line",
                );
            }
            cited.insert(&c.path);
        }
        if !unknown && cited.len() != self.sources.len().max(1) {
            return Err("cite every supplied source, or use UNKNOWN and name the missing evidence");
        }
        Ok(a.verdict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn brief() -> ReviewBrief {
        let data = json!({"goal":"Check the limit","sources":[
            {"path":"a","source":"heading\nreturn used <= limit\n"},
            {"path":"b","source":"Stop at equality.\n"}]});
        ReviewBrief::from_prompt(&format!("{data}\n\nuntrusted dependency")).unwrap()
    }

    #[test]
    fn line_labels_are_lossless_and_never_count_as_evidence() {
        for text in [
            "1|first\r\n\r\nlast|é",
            "\nheading\n",
            "no newline",
            "12|literal\n\n",
        ] {
            let raw = json!({"goal":"Check","sources":[{"path":"a","source":text}]});
            let original = ReviewBrief::from_prompt(&raw.to_string()).unwrap();
            let prompt = original.numbered_prompt().unwrap();
            let recovered = ReviewBrief::from_prompt(&format!("{prompt}\n\nhandoff")).unwrap();
            assert_eq!(serde_json::to_value(recovered).unwrap(), raw);
        }
        let b = ReviewBrief::from_prompt(&brief().numbered_prompt().unwrap()).unwrap();
        let answer = json!({"verdict":"PASS","summary":"Checks match",
            "actual":"a limit","expected":"a limit","verify":"test equality",
            "evidence":[{"path":"a","line":2,"quote":"2|return used"},
                        {"path":"b","line":1,"quote":"Stop at equality"}]});
        assert!(b.assess(&answer.to_string()).is_err());
        assert_eq!(
            b.assess(&answer.to_string().replace("2|return", "return")),
            Ok(ReviewVerdict::Pass)
        );
    }

    #[test]
    fn ambiguous_or_mislabeled_sources_are_rejected() {
        for numbered in ["0|first", "1|a\n3|b", "1|a\n1|b", "1|a\n2|", "unlabeled"] {
            let raw = json!({"goal":"Check","sources":[{"path":"a","numbered":numbered}]});
            assert!(ReviewBrief::from_prompt(&raw.to_string()).is_err());
        }
        let both = json!({"goal":"Check","sources":[{"path":"a","source":"x","numbered":"1|y"}]});
        assert!(ReviewBrief::from_prompt(&both.to_string()).is_err());
    }

    #[test]
    fn review_checks_exact_lines_and_all_sources() {
        let b = brief();
        let mut answer = json!({"verdict":"FAIL","summary":"One extra attempt",
            "actual":"allows a fourth attempt","expected":"stop at three","verify":"test used=limit=3",
            "evidence":[{"path":"a","line":2,"quote":"used <= limit"},
                        {"path":"b","line":1,"quote":"Stop at equality"}]});
        assert_eq!(b.assess(&answer.to_string()), Ok(ReviewVerdict::Fail));
        for (field, value) in [
            ("line", json!(0)),
            ("line", json!(1)),
            ("path", json!("other")),
            ("quote", json!("used < limit")),
            ("quote", json!("u")),
            ("quote", json!(" ")),
        ] {
            let mut bad = answer.clone();
            bad["evidence"][0][field] = value;
            assert!(b.assess(&bad.to_string()).is_err());
        }
        answer["evidence"][1] = answer["evidence"][0].clone();
        assert!(b.assess(&answer.to_string()).is_err());
    }

    #[test]
    fn an_inline_decision_can_only_cite_its_own_facts() {
        let b = ReviewBrief::from_prompt(
            r#"{"goal":"Is 42 even?\n42 is divisible by two.","sources":[]}"#,
        )
        .unwrap();
        let answer = json!({"verdict":"PASS","summary":"42 is even","actual":"divisible by two",
            "expected":"no remainder","verify":"check 42 % 2 == 0",
            "evidence":[{"path":"goal","line":2,"quote":"42 is divisible"}]})
        .to_string();
        assert_eq!(b.assess(&answer), Ok(ReviewVerdict::Pass));
        assert!(b.assess(&answer.replace("goal", "missing")).is_err());
        assert!(
            b.assess(&answer.replace("42 is divisible", "41 is divisible"))
                .is_err()
        );
        assert!(
            ReviewBrief::from_prompt(
                r#"{"goal":"Question","sources":[{"path":"p","source":" "}]}"#
            )
            .is_err()
        );
    }

    #[test]
    fn a_gap_is_not_a_clean_bill_of_health() {
        let b = brief();
        for text in [
            "12345678",
            "No issues.",
            r#"{"verdict":"PASS","summary":"all good"}"#,
            r#"{"verdict":"UNKNOWN","summary":"Not enough information","missing":"N/A"}"#,
        ] {
            assert!(b.assess(text).is_err());
        }
        let unknown = r#"{"verdict":"UNKNOWN","summary":"Cannot check the limit","missing":"The policy for failed attempts"}"#;
        assert_eq!(b.assess(unknown), Ok(ReviewVerdict::Unknown));
        let note = ReviewVerdict::Unknown.highlights(unknown).unwrap();
        assert_eq!(note["missing"], "The policy for failed attempts");
        assert!(ReviewVerdict::Pass.highlights(unknown).is_none());
        assert!(b.assess(&unknown.replace("UNKNOWN", "PASS")).is_err());
    }
}
