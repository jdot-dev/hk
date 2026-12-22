//! `hsk quota`: the Codex rate-limit gauge and advisory guard for scripts. Reads rollout metadata
//! only; it never starts Codex and never makes a model call.
use anyhow::{Result, anyhow};
use clap::Args;
use hsk_sources::{
    Environment, SourcesConfig,
    quota::{self, CodexGuard, FixedOffset, GuardLevel, QuotaStatus},
};
use std::{
    fs, io,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Args)]
pub(crate) struct Quota {
    /// Read existing HK configuration. Uses normal per-user paths when unset.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Print one JSON object.
    #[arg(long, conflicts_with = "check")]
    json: bool,
    /// Print one line; exit 0 below warn_percent, 1 at warn_percent, 2 at stop_percent.
    #[arg(long)]
    check: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Text,
    Json,
    Check,
}

impl Quota {
    pub(crate) fn run(self) -> Result<u8> {
        let environment = Environment::capture();
        let sources = crate::public_sources::load(&environment, self.config.as_deref())?;
        let path = self.config.clone().unwrap_or_else(|| {
            hsk_tui::RuntimeConfig::from_environment(&environment).config_path()
        });
        let guard = match fs::read_to_string(&path) {
            Ok(input) => CodexGuard::from_tui_config(&input)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => CodexGuard::default(),
            Err(_) => return Err(anyhow!("HK config unavailable")),
        };
        let now = now_ms();
        let status =
            quota::read(&sources, now).map_err(|e| anyhow!("codex sessions unreadable: {e}"))?;
        let format = if self.json {
            Format::Json
        } else if self.check {
            Format::Check
        } else {
            Format::Text
        };
        let (text, code) = render(&status, guard, now, offset(&status, now), format)?;
        println!("{text}");
        Ok(code)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
fn offset(status: &QuotaStatus, now_ms: u64) -> FixedOffset {
    quota::local_offset(
        status
            .sample
            .as_ref()
            .and_then(|s| s.resets_at)
            .unwrap_or((now_ms / 1000) as i64),
    )
}
fn age(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d {}h", secs / 86_400, secs % 86_400 / 3600),
    }
}

/// The Markdown section appended to `hk brief`: the same line as the cockpit footer.
pub(crate) fn brief_section(config: &SourcesConfig, now_ms: i64) -> String {
    let now = u64::try_from(now_ms).unwrap_or(0);
    let line = match quota::read(config, now) {
        Ok(status) => brief_line(&status, now, offset(&status, now)),
        Err(_) => "cx ? (Codex sessions unreadable)".into(),
    };
    format!("\n## Codex quota\n\n{line}\n")
}
pub(crate) fn brief_line(status: &QuotaStatus, now_ms: u64, offset: FixedOffset) -> String {
    let line = status.gauge(now_ms, offset);
    if status.sample.is_none() && !status.reason.is_empty() {
        format!("{line} ({})", status.reason)
    } else {
        line
    }
}

/// Output and exit code. Text and JSON exit 2 at the stop threshold and 0 otherwise; the check
/// form also exits 1 at the warning threshold. An unknown or expired reading never blocks.
pub(crate) fn render(
    status: &QuotaStatus,
    guard: CodexGuard,
    now_ms: u64,
    offset: FixedOffset,
    format: Format,
) -> Result<(String, u8)> {
    let level = status.level(guard, now_ms);
    let code = match format {
        Format::Check => level.exit_code(),
        _ => 2 * u8::from(level == GuardLevel::Stop),
    };
    let sample = status.sample.as_ref();
    let stale = sample.is_some_and(|s| s.expired(now_ms));
    let reset = sample
        .and_then(|s| s.resets_at)
        .and_then(|at| quota::reset_label(at, offset));
    let source_age = sample.map(|s| now_ms.saturating_sub(s.source_modified_ms));
    let text = match format {
        Format::Json => serde_json::to_string_pretty(&serde_json::json!({
            "used_percent": sample.map(|s| s.used_percent),
            "window_minutes": sample.and_then(|s| s.window_minutes),
            "resets_at": sample.and_then(|s| s.resets_at),
            "resets_local": reset,
            "source_age_secs": source_age.map(|ms| ms / 1000),
            "plan_type": sample.and_then(|s| s.plan_type.as_deref()),
            "stale": stale,
            "level": level.label(),
            "warn_percent": guard.warn_percent,
            "stop_percent": guard.stop_percent,
            "reason": (sample.is_none()).then_some(status.reason.as_str()),
        }))?,
        Format::Check => match sample {
            None => format!("unknown: no Codex rate-limit data ({})", status.reason),
            Some(s) if stale => format!(
                "unknown: last sample {}% is from a window that reset {}",
                s.percent(),
                reset.as_deref().unwrap_or("already")
            ),
            Some(s) => format!(
                "{}: Codex {} quota {}%{} (warn {}, stop {})",
                level.label(),
                quota::window_label(s.window_minutes),
                s.percent(),
                reset
                    .as_deref()
                    .map(|r| format!(", resets {r}"))
                    .unwrap_or_default(),
                guard.warn_percent,
                guard.stop_percent
            ),
        },
        Format::Text => match sample {
            None => format!("used       unknown ({})", status.reason),
            Some(s) => {
                let mut lines = vec![
                    format!(
                        "used       {}%{}",
                        s.percent(),
                        if stale {
                            " at the last sample; that window has reset, current use unknown"
                        } else {
                            ""
                        }
                    ),
                    format!(
                        "window     {}",
                        match s.window_minutes {
                            Some(m) => format!("{} ({m} min)", quota::window_label(Some(m))),
                            None => "unknown".into(),
                        }
                    ),
                    format!("resets     {}", reset.as_deref().unwrap_or("unknown")),
                    format!("source age {}", age(source_age.unwrap_or(0))),
                ];
                if let Some(plan) = &s.plan_type {
                    lines.push(format!("plan       {plan}"));
                }
                lines.push(format!(
                    "guard      {} (warn {}%, stop {}%)",
                    level.label(),
                    guard.warn_percent,
                    guard.stop_percent
                ));
                lines.join("\n")
            }
        },
    };
    Ok((text, code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hsk_sources::quota::QuotaSample;

    /// 2023-11-14T22:13:20Z; the reset is Tuesday 17:45 at UTC-5.
    const NOW: u64 = 1_700_000_000_000;
    const RESET: i64 = 1_700_001_900;

    fn status(used: f64, plan: Option<&str>) -> QuotaStatus {
        QuotaStatus {
            sample: Some(QuotaSample {
                used_percent: used,
                window_minutes: Some(10_080),
                resets_at: Some(RESET),
                plan_type: plan.map(str::to_owned),
                recorded_ms: NOW - 4_000_000,
                source_modified_ms: NOW - 3_900_000,
            }),
            reason: String::new(),
        }
    }
    fn zone() -> FixedOffset {
        FixedOffset::from_hours(-5).unwrap()
    }
    fn out(status: &QuotaStatus, format: Format) -> (String, u8) {
        render(status, CodexGuard::default(), NOW, zone(), format).unwrap()
    }

    #[test]
    fn text_output_lists_percent_window_reset_source_age_and_plan() {
        assert_eq!(
            out(&status(42.6, Some("pro")), Format::Text),
            (
                "used       42%\nwindow     weekly (10080 min)\nresets     Tue 17:45\nsource age 1h 5m\nplan       pro\nguard      ok (warn 70%, stop 90%)"
                    .into(),
                0
            )
        );
        let (text, code) = out(&status(72.0, None), Format::Text);
        assert!(!text.contains("plan"), "{text}");
        assert!(
            text.ends_with("guard      warn (warn 70%, stop 90%)"),
            "{text}"
        );
        assert_eq!(code, 0);
        assert_eq!(out(&status(90.0, None), Format::Text).1, 2);
    }

    #[test]
    fn json_output_has_every_field_and_the_same_exit_code() {
        let (text, code) = out(&status(93.5, Some("pro")), Format::Json);
        assert_eq!(code, 2);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({
                "used_percent": 93.5, "window_minutes": 10080, "resets_at": RESET,
                "resets_local": "Tue 17:45", "source_age_secs": 3900, "plan_type": "pro",
                "stale": false, "level": "stop", "warn_percent": 70, "stop_percent": 90,
                "reason": null,
            })
        );
        let (text, code) = out(&QuotaStatus::unknown("no files"), Format::Json);
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(code, 0);
        assert_eq!(value["used_percent"], serde_json::Value::Null);
        assert_eq!(value["level"], "unknown");
        assert_eq!(value["reason"], "no files");
    }

    #[test]
    fn check_prints_one_line_and_exits_0_1_2_at_the_thresholds() {
        for (used, code, word) in [
            (0.0, 0, "ok"),
            (69.9, 0, "ok"),
            (70.0, 1, "warn"),
            (89.9, 1, "warn"),
            (90.0, 2, "stop"),
            (100.0, 2, "stop"),
        ] {
            let (text, got) = out(&status(used, None), Format::Check);
            assert_eq!(got, code, "{used}");
            assert_eq!(text.lines().count(), 1);
            assert_eq!(
                text,
                format!(
                    "{word}: Codex weekly quota {}%, resets Tue 17:45 (warn 70, stop 90)",
                    used.floor()
                )
            );
        }
        let custom = CodexGuard {
            warn_percent: 10,
            stop_percent: 20,
        };
        let run = |used| {
            render(&status(used, None), custom, NOW, zone(), Format::Check)
                .unwrap()
                .1
        };
        assert_eq!((run(9.0), run(10.0), run(20.0)), (0, 1, 2));
    }

    #[test]
    fn unknown_and_expired_readings_never_block() {
        let unknown = QuotaStatus::unknown("no rollout files started in the last 30 days");
        assert_eq!(
            out(&unknown, Format::Check),
            (
                "unknown: no Codex rate-limit data (no rollout files started in the last 30 days)"
                    .into(),
                0
            )
        );
        assert_eq!(
            out(&unknown, Format::Text),
            (
                "used       unknown (no rollout files started in the last 30 days)".into(),
                0
            )
        );
        let later = RESET as u64 * 1000 + 1;
        let expired = |format| {
            render(
                &status(99.0, None),
                CodexGuard::default(),
                later,
                zone(),
                format,
            )
            .unwrap()
        };
        assert_eq!(
            expired(Format::Check),
            (
                "unknown: last sample 99% is from a window that reset Tue 17:45".into(),
                0
            )
        );
        let (text, code) = expired(Format::Text);
        assert_eq!(code, 0);
        assert!(text.starts_with("used       99% at the last sample; that window has reset"));
        assert!(
            text.ends_with("guard      unknown (warn 70%, stop 90%)"),
            "{text}"
        );
    }

    #[test]
    fn brief_line_matches_the_footer_and_explains_a_missing_reading() {
        assert_eq!(
            brief_line(&status(42.0, None), NOW, zone()),
            "cx 42% · resets Tue 17:45"
        );
        assert_eq!(
            brief_line(
                &QuotaStatus::unknown("none has rate-limit data"),
                NOW,
                zone()
            ),
            "cx ? (none has rate-limit data)"
        );
        assert_eq!(age(59_000), "59s");
        assert_eq!(age(3_599_000), "59m");
        assert_eq!(age(90_000_000), "1d 1h");
    }
}
