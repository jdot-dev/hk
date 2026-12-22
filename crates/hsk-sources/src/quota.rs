//! Codex rate-limit quota: one normalized sample, advisory guard thresholds and display text.
pub use jiff::tz::Offset as FixedOffset;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};

/// Footer colour changes to the "needs you" role at this used percentage.
pub const TONE_NEEDS_YOU_PERCENT: f64 = 60.0;
/// Footer colour changes to the "failed" role at this used percentage.
pub const TONE_FAILED_PERCENT: f64 = 85.0;

/// One rate-limit observation from a rollout's token-count record; never message content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaSample {
    /// Used share of the longest reported window, 0 to 100.
    pub used_percent: f64,
    /// Window length in minutes (10080 is weekly), when reported.
    pub window_minutes: Option<u64>,
    /// Window reset as epoch seconds, when reported.
    pub resets_at: Option<i64>,
    /// Subscription plan label, when reported.
    pub plan_type: Option<String>,
    /// Epoch milliseconds of the record, or of its file when the record has no timestamp.
    pub recorded_ms: u64,
    /// Modification time of the rollout file the sample came from, epoch milliseconds.
    pub source_modified_ms: u64,
}

/// The newest quota sample across recent rollouts, or why there is none.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaStatus {
    /// Newest sample, if any record carried rate-limit data.
    pub sample: Option<QuotaSample>,
    /// Why no sample is available; empty when there is one.
    pub reason: String,
}

/// Advisory thresholds from the `[codex_guard]` config section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexGuard {
    /// A persistent strip appears at or above this used percentage.
    pub warn_percent: u8,
    /// The strip turns to the failed colour and `hsk quota` exits 2 at or above this percentage.
    pub stop_percent: u8,
}
impl Default for CodexGuard {
    fn default() -> Self {
        Self {
            warn_percent: 70,
            stop_percent: 90,
        }
    }
}
impl CodexGuard {
    /// Read `[codex_guard]` from an HK config document; defaults when the section is absent.
    pub fn from_tui_config(input: &str) -> Result<Self, crate::SourceError> {
        let invalid = || crate::SourceError::Decode("codex_guard config");
        let doc: toml::Table = toml::from_str(input).map_err(|_| invalid())?;
        match doc.get("codex_guard") {
            Some(section) => section.clone().try_into().map_err(|_| invalid()),
            None => Ok(Self::default()),
        }
    }
    /// Classify a used percentage.
    pub fn level(&self, used_percent: f64) -> GuardLevel {
        if used_percent >= f64::from(self.stop_percent) {
            GuardLevel::Stop
        } else if used_percent >= f64::from(self.warn_percent) {
            GuardLevel::Warn
        } else {
            GuardLevel::Clear
        }
    }
}

/// Guard outcome; ordered so that a later variant is more severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardLevel {
    /// No current sample: nothing is known, so nothing is flagged.
    Unknown,
    /// Below the warning threshold.
    Clear,
    /// At or above the warning threshold.
    Warn,
    /// At or above the stop threshold.
    Stop,
}
impl GuardLevel {
    /// Exit code of `hsk quota --check`: 0 below warn or unknown, 1 at warn, 2 at stop.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Unknown | Self::Clear => 0,
            Self::Warn => 1,
            Self::Stop => 2,
        }
    }
    /// Short lowercase label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Clear => "ok",
            Self::Warn => "warn",
            Self::Stop => "stop",
        }
    }
}

/// Theme role for the footer gauge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Under 60%, unknown, or a sample whose window has already reset.
    Normal,
    /// 60% to under 85%.
    NeedsYou,
    /// 85% and above.
    Failed,
}

/// Local UTC offset at an instant, from the process time zone.
pub fn local_offset(epoch_secs: i64) -> FixedOffset {
    Timestamp::from_second(epoch_secs)
        .map(|ts| TimeZone::system().to_offset(ts))
        .unwrap_or(FixedOffset::UTC)
}

/// `Tue 17:45` for a reset instant in the given zone.
pub fn reset_label(resets_at: i64, offset: FixedOffset) -> Option<String> {
    let instant = Timestamp::from_second(resets_at).ok()?;
    Some(offset.to_datetime(instant).strftime("%a %H:%M").to_string())
}

/// `weekly`, `5h window`, `3d window` or `window` for a window length.
pub fn window_label(minutes: Option<u64>) -> String {
    match minutes {
        Some(10_080) => "weekly".into(),
        Some(m) if m > 0 && m % 1440 == 0 => format!("{}d window", m / 1440),
        Some(m) if m > 0 && m % 60 == 0 => format!("{}h window", m / 60),
        Some(m) if m > 0 => format!("{m}min window"),
        _ => "window".into(),
    }
}

impl QuotaSample {
    /// Whole percent shown to people; floored so the text never runs ahead of a threshold.
    pub fn percent(&self) -> u8 {
        self.used_percent.clamp(0.0, 100.0).floor() as u8
    }
    /// True when the window this sample describes has already reset.
    pub fn expired(&self, now_ms: u64) -> bool {
        self.resets_at
            .is_some_and(|at| at.saturating_mul(1000) <= i64::try_from(now_ms).unwrap_or(i64::MAX))
    }
}

impl QuotaStatus {
    /// A status with no sample and the reason.
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            sample: None,
            reason: reason.into(),
        }
    }
    /// The sample, unless its window has already reset.
    pub fn current(&self, now_ms: u64) -> Option<&QuotaSample> {
        self.sample.as_ref().filter(|s| !s.expired(now_ms))
    }
    /// Guard classification; an expired or missing sample is `Unknown`.
    pub fn level(&self, guard: CodexGuard, now_ms: u64) -> GuardLevel {
        self.current(now_ms)
            .map_or(GuardLevel::Unknown, |s| guard.level(s.used_percent))
    }
    /// Footer colour role.
    pub fn tone(&self, now_ms: u64) -> Tone {
        match self.current(now_ms).map(|s| s.used_percent) {
            Some(p) if p >= TONE_FAILED_PERCENT => Tone::Failed,
            Some(p) if p >= TONE_NEEDS_YOU_PERCENT => Tone::NeedsYou,
            _ => Tone::Normal,
        }
    }
    /// `cx 42% · resets Tue 17:45`; `cx ?` only when no record had rate-limit data.
    pub fn gauge(&self, now_ms: u64, offset: FixedOffset) -> String {
        let Some(sample) = &self.sample else {
            return "cx ?".into();
        };
        let reset = sample.resets_at.and_then(|at| reset_label(at, offset));
        match (reset, sample.expired(now_ms)) {
            (Some(reset), false) => format!("cx {}% · resets {reset}", sample.percent()),
            (Some(reset), true) => format!("cx {}% · stale, reset {reset}", sample.percent()),
            (None, _) => format!("cx {}%", sample.percent()),
        }
    }
    /// Short gauge without the reset time, for narrow terminals.
    pub fn gauge_short(&self) -> String {
        match &self.sample {
            Some(sample) => format!("cx {}%", sample.percent()),
            None => "cx ?".into(),
        }
    }
    /// `Codex weekly quota 72%, resets Tue 17:45` at or above the warning threshold.
    pub fn strip(
        &self,
        guard: CodexGuard,
        now_ms: u64,
        offset: FixedOffset,
    ) -> Option<(GuardLevel, String)> {
        let level = self.level(guard, now_ms);
        if level < GuardLevel::Warn {
            return None;
        }
        let sample = self.current(now_ms)?;
        let mut text = format!(
            "Codex {} quota {}%",
            window_label(sample.window_minutes),
            sample.percent()
        );
        if let Some(reset) = sample.resets_at.and_then(|at| reset_label(at, offset)) {
            text.push_str(&format!(", resets {reset}"));
        }
        Some((level, text))
    }
    /// One sentence for the sources overlay: the sample's provenance, or why there is none.
    pub fn explain(&self, now_ms: u64) -> String {
        match &self.sample {
            Some(sample) => format!(
                "quota {}% from a record {}s old{}",
                sample.percent(),
                now_ms.saturating_sub(sample.recorded_ms) / 1000,
                if sample.expired(now_ms) {
                    " (its window has since reset)"
                } else {
                    ""
                }
            ),
            None if self.reason.is_empty() => "quota unknown: not read yet".into(),
            None => format!("quota unknown: {}", self.reason),
        }
    }
}

/// Read the current quota once from the configured sessions root.
pub fn read(config: &crate::SourcesConfig, now_ms: u64) -> Result<QuotaStatus, String> {
    let mut reader = crate::codex::CodexReader::default();
    match reader.refresh(config, now_ms).error {
        Some(error) => Err(error),
        None => Ok(reader.quota().clone()),
    }
}
