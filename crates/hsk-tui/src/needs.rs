//! "Needs you": rows that carry explicit owner-attention evidence, with source coverage.
//!
//! Explicit owner reviews, blocked Kanban cards and failed cron jobs are operator work.
//! Other sources require their reader to signal owner attention. A retry cooldown, idle pane
//! or high device utilization alone supplies no evidence of a required human decision.
//!
//! Privacy: the constructor consumes rows the caller has already passed through the shared
//! visibility filter (see [`public_rows`]); this module never inspects titles to decide
//! visibility.
use crate::{
    app::{App, Effect, Screen, Source},
    attention::{Attention, DAY_MS, Hidden, WEEK_MS},
    theme, widgets as w,
};
use crossterm::event::KeyCode;
use hsk_sources::{FleetItem, ItemState, SourceKind, SourcesConfig};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

/// Longest title or reason carried into the view, in characters.
pub(crate) const TEXT_LIMIT: usize = 200;
/// Most attention rows retained; the remainder is counted, never listed.
pub(crate) const ROW_LIMIT: usize = 500;
/// Fallback reason when a source reported the explicit state without a reason.
pub(crate) const NO_REASON: &str = "owner review required (source gave no reason)";
/// Sources that can produce fleet rows; catalog sources never carry attention evidence.
pub(crate) const FLEET_SOURCES: [Source; 10] = [
    Source::Runs,
    Source::Tmux,
    Source::Kanban,
    Source::Codex,
    Source::Claude,
    Source::Hermes,
    Source::Omp,
    Source::Dags,
    Source::Cron,
    Source::LocalAi,
];

/// Apply the shared visibility policy before selecting, counting or ordering attention rows.
pub(crate) fn public_rows<'a>(
    config: &SourcesConfig,
    rows: impl Iterator<Item = &'a FleetItem> + 'a,
) -> impl Iterator<Item = &'a FleetItem> + 'a {
    let policy = hsk_sources::Visibility::new(config);
    rows.filter(move |row| policy.allows_item(row))
}

/// True only for rows whose reader recorded explicit owner-attention evidence.
pub(crate) fn is_attention(item: &FleetItem) -> bool {
    item.state == ItemState::NeedsYou
        || matches!(
            (item.source, item.state),
            (SourceKind::Kanban, ItemState::Blocked) | (SourceKind::Cron, ItemState::Failed)
        )
}

/// The one definition of "needs you": explicit attention evidence that the owner has neither
/// acknowledged (with no activity since) nor snoozed. The Fleet group and its count, the pulse
/// bar, the header tab and the Needs you screen all decide membership here.
pub(crate) fn needs_you(item: &FleetItem, attention: &Attention, now: u64) -> bool {
    is_attention(item) && attention.hidden(&item.key, item.updated_ms, now).is_none()
}

/// Fleet headings in display order.
pub(crate) const GROUPS: [&str; 5] = [
    "needs you",
    "failed / blocked",
    "running",
    "waiting",
    "quiet",
];

/// The Fleet heading a row is listed under. Acknowledged and snoozed rows are quiet; failures
/// and blocks that carry no owner-attention evidence keep their own heading.
pub(crate) fn group(item: &FleetItem, attention: &Attention, now: u64) -> &'static str {
    if needs_you(item, attention, now) {
        return GROUPS[0];
    }
    if is_attention(item) {
        return GROUPS[4];
    }
    match item.state {
        ItemState::Failed | ItemState::Blocked => GROUPS[1],
        ItemState::Running => GROUPS[2],
        ItemState::Waiting => GROUPS[3],
        _ => GROUPS[4],
    }
}

/// Sort rank of a Fleet heading, so rows always sort in heading order.
pub(crate) fn group_rank(group: &str) -> u8 {
    GROUPS
        .iter()
        .position(|g| *g == group)
        .unwrap_or(GROUPS.len()) as u8
}

/// Age bucket of an attention row on the Needs you screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bucket {
    /// Evidence from the last 24 hours.
    Day,
    /// Evidence from the last seven days.
    Week,
    /// Anything older, and rows whose source recorded no time.
    Older,
}
impl Bucket {
    /// Bucket for evidence recorded at `when_ms`.
    pub(crate) fn of(when_ms: Option<u64>, now: u64) -> Self {
        match when_ms.map(|t| now.saturating_sub(t)) {
            Some(age) if age <= DAY_MS => Self::Day,
            Some(age) if age <= WEEK_MS => Self::Week,
            _ => Self::Older,
        }
    }
    /// Heading text, before upper-casing.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Day => "last 24 hours",
            Self::Week => "this week",
            Self::Older => "older",
        }
    }
}

/// Selection key of the `OLDER` line, which is a row of its own; never a fleet key.
pub(crate) const OLDER_ROW: &str = "\u{1}older";

/// One line of the Needs you list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Row {
    /// A bucket heading with the number of rows beneath it; not selectable.
    Heading(Bucket, usize),
    /// The `OLDER` line: selectable, Enter expands or collapses the bucket.
    Older {
        /// Rows in the bucket.
        count: usize,
        /// Whether its rows are listed.
        open: bool,
    },
    /// An attention row, by index into [`NeedsView::needs`].
    Need(usize),
}

/// What the cockpit knows about one enabled fleet source's latest refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Observation {
    /// The latest refresh succeeded at `at`; `skipped` malformed records were left out.
    Observed { at: u64, skipped: u32 },
    /// The latest refresh failed; rows, if any, are retained from the `last_good` refresh.
    Unavailable {
        error: String,
        last_good: Option<u64>,
    },
    /// No refresh has completed yet.
    Pending,
}
impl Observation {
    fn complete(&self) -> bool {
        matches!(self, Self::Observed { skipped: 0, .. })
    }
}

/// One explicit attention row, already sanitized and bounded for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Need {
    /// Source-qualified fleet key, used for navigation only and never printed.
    pub(crate) key: String,
    pub(crate) source: SourceKind,
    pub(crate) title: String,
    pub(crate) reason: String,
    /// False when the reader supplied no reason and [`NO_REASON`] is shown.
    pub(crate) explicit_reason: bool,
    /// Evidence time in epoch milliseconds, when the source recorded one.
    pub(crate) when_ms: Option<u64>,
    /// The row's source is currently unavailable; the row is retained from its last success.
    pub(crate) stale: bool,
    /// Set for an acknowledged or snoozed row, which is listed only on request.
    pub(crate) hidden: Option<Hidden>,
}

/// Attention rows, newest known evidence first, plus the coverage that produced them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct NeedsView {
    pub(crate) needs: Vec<Need>,
    /// Listed rows beyond [`ROW_LIMIT`].
    pub(crate) omitted: usize,
    /// Rows that need the owner now, including any beyond the row limit.
    pub(crate) active: usize,
    /// Acknowledged or snoozed rows, whether or not they are listed.
    pub(crate) hidden: usize,
    pub(crate) observations: Vec<(Source, Observation)>,
    scan_scopes: BTreeMap<Source, String>,
}
impl NeedsView {
    /// Select and order attention rows from rows the caller has already filtered for visibility.
    #[cfg(test)]
    pub(crate) fn from_public_rows<'a>(
        rows: impl IntoIterator<Item = &'a FleetItem>,
        observations: Vec<(Source, Observation)>,
    ) -> Self {
        Self::build(rows, observations, &Attention::default(), 0, false)
    }
    /// As [`Self::from_public_rows`], applying acknowledgements and snoozes at `now`;
    /// `show_hidden` also lists the rows they hide.
    pub(crate) fn build<'a>(
        rows: impl IntoIterator<Item = &'a FleetItem>,
        observations: Vec<(Source, Observation)>,
        attention: &Attention,
        now: u64,
        show_hidden: bool,
    ) -> Self {
        let unavailable: BTreeSet<Source> = observations
            .iter()
            .filter(|(_, o)| matches!(o, Observation::Unavailable { .. }))
            .map(|(s, _)| *s)
            .collect();
        let mut seen = BTreeSet::new();
        let (mut active, mut hidden_count) = (0, 0);
        let mut needs: Vec<Need> = rows
            .into_iter()
            .filter(|item| is_attention(item) && seen.insert(item.key.as_str()))
            .filter_map(|item| {
                // Membership is `needs_you`; the hidden reason is kept for the dimmed listing.
                let hidden = if needs_you(item, attention, now) {
                    active += 1;
                    None
                } else {
                    hidden_count += 1;
                    attention.hidden(&item.key, item.updated_ms, now)
                };
                if hidden.is_some() && !show_hidden {
                    return None;
                }
                let reason = item
                    .attention
                    .as_deref()
                    .map(|r| sanitize(r, TEXT_LIMIT))
                    .filter(|r| !r.is_empty());
                let title = sanitize(&item.title, TEXT_LIMIT);
                Some(Need {
                    key: item.key.clone(),
                    source: item.source,
                    title: if title.is_empty() {
                        theme::source_name(item.source).into()
                    } else {
                        title
                    },
                    explicit_reason: reason.is_some(),
                    reason: reason.unwrap_or_else(|| {
                        match (item.source, item.state) {
                            (SourceKind::Kanban, ItemState::Blocked) => {
                                "card blocked (source gave no reason)"
                            }
                            (SourceKind::Cron, ItemState::Failed) => {
                                "cron run failed (source gave no reason)"
                            }
                            _ => NO_REASON,
                        }
                        .into()
                    }),
                    when_ms: (item.updated_ms > 0).then_some(item.updated_ms),
                    stale: unavailable.contains(&Source::of(item.source)),
                    hidden,
                })
            })
            .collect();
        let order = |s: SourceKind| FLEET_SOURCES.iter().position(|f| *f == Source::of(s));
        // Newest known evidence first; unknown times last; then source order and key.
        needs.sort_by(|a, b| {
            a.when_ms
                .is_none()
                .cmp(&b.when_ms.is_none())
                .then(b.when_ms.cmp(&a.when_ms))
                .then(order(a.source).cmp(&order(b.source)))
                .then_with(|| a.key.cmp(&b.key))
        });
        let omitted = needs.len().saturating_sub(ROW_LIMIT);
        needs.truncate(ROW_LIMIT);
        Self {
            needs,
            omitted,
            active,
            hidden: hidden_count,
            observations,
            scan_scopes: BTreeMap::new(),
        }
    }
    /// The list as drawn: bucket headings, rows newest first, and `OLDER` collapsed to one
    /// line unless `older_open`.
    pub(crate) fn rows(&self, now: u64, older_open: bool) -> Vec<Row> {
        let mut rows = vec![];
        for bucket in [Bucket::Day, Bucket::Week, Bucket::Older] {
            let members: Vec<usize> = (0..self.needs.len())
                .filter(|i| Bucket::of(self.needs[*i].when_ms, now) == bucket)
                .collect();
            if members.is_empty() {
                continue;
            }
            let listed = if bucket == Bucket::Older {
                rows.push(Row::Older {
                    count: members.len(),
                    open: older_open,
                });
                older_open
            } else {
                rows.push(Row::Heading(bucket, members.len()));
                true
            };
            if listed {
                rows.extend(members.into_iter().map(Row::Need));
            }
        }
        rows
    }
    /// Selection key of a row, or `None` for a heading.
    pub(crate) fn row_key(&self, row: Row) -> Option<&str> {
        match row {
            Row::Heading(..) => None,
            Row::Older { .. } => Some(OLDER_ROW),
            Row::Need(i) => self.needs.get(i).map(|n| n.key.as_str()),
        }
    }
    fn observation(&self, source: Source, observation: &Observation, now: u64) -> String {
        let result = observation_text(observation, now);
        match self.scan_scopes.get(&source) {
            Some(scope) => format!("{result} · {scope}"),
            None => result,
        }
    }
    /// Rows that need the owner now, including any omitted beyond the row limit.
    pub(crate) fn total(&self) -> usize {
        self.active
    }
    /// Every enabled fleet source refreshed successfully with no unreadable records.
    pub(crate) fn complete(&self) -> bool {
        !self.observations.is_empty() && self.observations.iter().all(|(_, o)| o.complete())
    }
    /// Labels of sources whose latest observation is missing, failed, or partial.
    pub(crate) fn gaps(&self) -> Vec<String> {
        self.observations
            .iter()
            .filter(|(_, o)| !o.complete())
            .map(|(s, o)| {
                format!(
                    "{} {}",
                    s.label(),
                    match o {
                        Observation::Observed { .. } => "partial",
                        Observation::Unavailable { .. } => "unavailable",
                        Observation::Pending => "not yet observed",
                    }
                )
            })
            .collect()
    }
    /// One sentence stating the result and whether coverage was complete.
    pub(crate) fn headline(&self) -> String {
        let total = self.total();
        if self.observations.is_empty() {
            return if total == 0 {
                "No fleet sources are enabled, so attention cannot be observed.".into()
            } else {
                format!("{total} need you; no enabled source reported coverage.")
            };
        }
        let observed = self
            .observations
            .iter()
            .filter(|(_, o)| matches!(o, Observation::Observed { .. }))
            .count();
        let sources = self.observations.len();
        let coverage = format!("{observed}/{sources} enabled sources observed");
        match (total, self.complete()) {
            (0, true) => format!("Nothing needs you; {coverage}."),
            (0, false) => format!(
                "No attention found, but coverage is incomplete ({coverage}; {}).",
                self.gaps().join(", ")
            ),
            (n, true) => format!("{n} need you; {coverage}."),
            (n, false) => format!(
                "{n} need you; coverage is incomplete ({coverage}; {}).",
                self.gaps().join(", ")
            ),
        }
    }
    /// Plain-text listing for one-shot output; bounded, sanitized, and free of keys and paths.
    pub(crate) fn report(&self, now: u64) -> String {
        let mut out = format!("Needs you: {}\n", self.headline());
        for need in &self.needs {
            out.push_str(&format!(
                "- {}  {}: {} -- {}{}\n",
                when(need.when_ms, now),
                theme::source_name(need.source),
                need.title,
                match need.hidden {
                    Some(hidden) => hidden.label(),
                    None => need.reason.clone(),
                },
                if need.stale {
                    "  [stale: source unavailable]"
                } else {
                    ""
                }
            ));
        }
        if self.omitted > 0 {
            out.push_str(&format!("- ... and {} more\n", self.omitted));
        }
        if self.hidden > 0 {
            out.push_str(&format!("Acknowledged or snoozed: {}\n", self.hidden));
        }
        out.push_str("Needs-you sources:\n");
        for (source, observation) in &self.observations {
            out.push_str(&format!(
                "{}: {}\n",
                source.label(),
                self.observation(*source, observation, now)
            ));
        }
        out
    }
}

/// Age of known evidence, or `unknown` when the source recorded no time.
pub(crate) fn when(when_ms: Option<u64>, now: u64) -> String {
    when_ms
        .map(|t| format!("{} ago", theme::age(now.saturating_sub(t))))
        .unwrap_or_else(|| "unknown".into())
}

fn observation_text(o: &Observation, now: u64) -> String {
    match o {
        Observation::Observed { at, skipped: 0 } => {
            format!("observed {} ago", theme::age(now.saturating_sub(*at)))
        }
        Observation::Observed { at, skipped } => format!(
            "partial, observed {} ago with {skipped} unreadable records skipped",
            theme::age(now.saturating_sub(*at))
        ),
        Observation::Unavailable { error, last_good } => format!(
            "unavailable ({}){}",
            sanitize(error, TEXT_LIMIT),
            last_good
                .map(|t| format!(
                    "; rows retained from {} ago",
                    theme::age(now.saturating_sub(t))
                ))
                .unwrap_or_else(|| "; never observed".into())
        ),
        Observation::Pending => "not yet observed".into(),
    }
}

/// One line of display-safe text: no control, bidi or zero-width characters, bounded length.
pub(crate) fn sanitize(text: &str, limit: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    let line = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let mut clipped: String = line.chars().take(limit.saturating_sub(3)).collect();
    clipped.push_str("...");
    clipped
}

impl App {
    /// Build the attention view from current fleet state and per-source observations.
    pub(crate) fn needs_view(&self) -> NeedsView {
        let observations = FLEET_SOURCES
            .into_iter()
            .filter(|s| self.config.enabled_sources.iter().any(|n| n == s.label()))
            .map(|source| {
                let observation = match self.freshness.get(&source) {
                    None => Observation::Pending,
                    Some(f) => match &f.error {
                        Some(error) => Observation::Unavailable {
                            error: error.clone(),
                            // Fleet rows are stored only by a successful refresh.
                            last_good: self.fleet.contains_key(&source).then_some(f.at),
                        },
                        None => Observation::Observed {
                            at: f.at,
                            skipped: self.skipped.get(&source).copied().unwrap_or(0),
                        },
                    },
                };
                (source, observation)
            })
            .collect();
        let rows = public_rows(&self.config.sources, self.fleet.values().flatten());
        let mut view = NeedsView::build(
            rows,
            observations,
            &self.attention,
            self.now,
            self.attention.show_hidden,
        );
        let config = &self.config.sources;
        let visibility = hsk_sources::Visibility::new(config);
        for (source, _) in &view.observations {
            let scope = match source {
                Source::Runs => format!("inactive ledger horizon {}d", config.max_age_days),
                Source::Codex => format!(
                    "{}d / at most {} sessions",
                    config.codex_days, config.codex_limit
                ),
                Source::Hermes | Source::Claude | Source::Omp => format!(
                    "{}d / at most {} sessions",
                    config.agent_days, config.agent_limit
                ),
                Source::Kanban => format!(
                    "{} configured public boards",
                    config
                        .boards
                        .iter()
                        .filter(
                            |b| visibility.allows_board(b) && hsk_sources::kanban::valid_board(b)
                        )
                        .count()
                ),
                Source::Cron => "current jobs / latest recorded execution per job".to_owned(),
                Source::Tmux | Source::LocalAi => "current snapshot".to_owned(),
                _ => continue,
            };
            view.scan_scopes.insert(*source, scope);
        }
        view
    }
    /// Whether `item` needs the owner now: the single rule, with this cockpit's state.
    pub(crate) fn needs_you(&self, item: &FleetItem) -> bool {
        needs_you(item, &self.attention, self.now)
    }
    /// Rows that need the owner now across the whole public fleet; the header tab's count.
    pub(crate) fn needs_count(&self) -> usize {
        let mut seen = BTreeSet::new();
        public_rows(&self.config.sources, self.fleet.values().flatten())
            .filter(|item| self.needs_you(item) && seen.insert(item.key.as_str()))
            .count()
    }
    /// Label under which the pulse bar counts a row; "needs you" follows the single rule.
    pub(crate) fn pulse_label(&self, item: &FleetItem) -> &'static str {
        if self.needs_you(item) {
            GROUPS[0]
        } else if is_attention(item) {
            "set aside"
        } else {
            theme::state_name(item.state)
        }
    }
    /// The strip content for a Fleet row: an acknowledged or snoozed row says so in its detail.
    pub(crate) fn fleet_row<'a>(&self, item: &'a FleetItem) -> Cow<'a, FleetItem> {
        match self
            .attention
            .hidden(&item.key, item.updated_ms, self.now)
            .filter(|_| is_attention(item))
        {
            Some(hidden) => {
                let mut row = item.clone();
                row.attention = None;
                row.detail = hidden.label();
                Cow::Owned(row)
            }
            None => Cow::Borrowed(item),
        }
    }
    /// Index into `rows` of the remembered selection, defaulting to the first selectable row.
    pub(crate) fn needs_cursor(&self, view: &NeedsView, rows: &[Row]) -> Option<usize> {
        self.needs_key
            .as_deref()
            .and_then(|k| rows.iter().position(|r| view.row_key(*r) == Some(k)))
            .or_else(|| rows.iter().position(selectable))
    }
    fn attention_apply(
        &mut self,
        key: &str,
        updated_ms: u64,
        title: &str,
        action: char,
    ) -> Vec<Effect> {
        let title = sanitize(title, 48);
        let (save, text) = match action {
            'a' => (
                self.attention.ack(key, updated_ms, self.now),
                format!("Acknowledged: {title}  (u undoes)"),
            ),
            'z' => (
                self.attention.snooze(key, updated_ms, self.now, DAY_MS),
                format!("Snoozed 24 hours: {title}  (u undoes)"),
            ),
            _ => (
                self.attention.snooze(key, updated_ms, self.now, WEEK_MS),
                format!("Snoozed 7 days: {title}  (u undoes)"),
            ),
        };
        self.notice = text;
        self.refilter();
        save.map(|s| Effect::SaveAttention(Box::new(s)))
            .into_iter()
            .collect()
    }
    fn attention_undo(&mut self) -> Vec<Effect> {
        let Some((key, save)) = self.attention.undo() else {
            self.notice = "Nothing to undo".into();
            return vec![];
        };
        let title = self
            .fleet
            .values()
            .flatten()
            .find(|i| i.key == key)
            .map(|i| sanitize(&i.title, 48))
            .unwrap_or_else(|| "item no longer listed".into());
        self.notice = format!("Undid the last ack or snooze: {title}");
        self.refilter();
        if self.screen == Screen::NeedsYou {
            self.needs_key = Some(key);
        }
        save.map(|s| Effect::SaveAttention(Box::new(s)))
            .into_iter()
            .collect()
    }
    /// `a`, `z`, `Z` and `u` on Fleet; ack and snooze apply to rows in the NEEDS YOU group.
    pub(crate) fn fleet_attention_key(&mut self, code: KeyCode) -> Vec<Effect> {
        let action = match code {
            KeyCode::Char('u') => {
                let mut effects = self.attention_undo();
                effects.extend(self.selected_effect());
                return effects;
            }
            KeyCode::Char(c @ ('a' | 'z' | 'Z')) => c,
            _ => return vec![],
        };
        let Some(item) = self.visible.get(self.selected).cloned() else {
            return vec![];
        };
        if !self.needs_you(&item) {
            self.notice = if is_attention(&item) {
                "Already acknowledged or snoozed  (u undoes the last action)"
            } else {
                "Only NEEDS YOU rows can be acknowledged or snoozed"
            }
            .into();
            return vec![];
        }
        // The row leaves the group; keep the cursor on the row that takes its place.
        let index = self.selected;
        let mut effects = self.attention_apply(&item.key, item.updated_ms, &item.title, action);
        self.selected = index.min(self.visible.len().saturating_sub(1));
        effects.extend(self.selected_effect());
        effects
    }
    /// Every key of the Needs you screen: selection, open, ack, snooze, undo and the toggle.
    pub(crate) fn needs_screen_key(&mut self, code: KeyCode) -> Vec<Effect> {
        let view = self.needs_view();
        let rows = view.rows(self.now, self.attention.older_open);
        let cursor = self.needs_cursor(&view, &rows);
        match code {
            code if crate::app::navigation(code) => {
                let Some(at) = cursor else {
                    return vec![];
                };
                let height = self
                    .viewport
                    .1
                    .saturating_sub(6 + u16::from(crate::quota_ui::strip(self).is_some()));
                let page = usize::from(
                    list_end(height, view.observations.len())
                        .saturating_sub(5)
                        .max(1),
                );
                let target = crate::app::list_position(code, at, rows.len(), page);
                let next = if target < at || code == KeyCode::Home {
                    rows[..=target]
                        .iter()
                        .rposition(selectable)
                        .or_else(|| rows.iter().position(selectable))
                } else {
                    rows[target..]
                        .iter()
                        .position(selectable)
                        .map(|i| target + i)
                        .or_else(|| rows.iter().rposition(selectable))
                }
                .unwrap_or(at);
                self.needs_key = view.row_key(rows[next]).map(str::to_owned);
                self.selection_at = self.now;
            }
            KeyCode::Enter => match cursor.map(|at| rows[at]) {
                Some(Row::Older { .. }) => {
                    self.attention.older_open = !self.attention.older_open;
                    self.needs_key = Some(OLDER_ROW.into());
                }
                // Open the row in Fleet, as Runs does, so detail and evidence load there.
                Some(Row::Need(i)) => {
                    let key = view.needs[i].key.clone();
                    self.needs_key = Some(key.clone());
                    self.filter = key.clone();
                    self.group = None;
                    self.screen = Screen::Fleet;
                    self.refilter();
                    if let Some(i) = self.visible.iter().position(|v| v.key == key) {
                        self.selected = i;
                    }
                    return self.selected_effect();
                }
                _ => {}
            },
            KeyCode::Char('A') => {
                self.attention.show_hidden = !self.attention.show_hidden;
                self.notice = if self.attention.show_hidden {
                    format!("Showing {} acknowledged or snoozed", view.hidden)
                } else {
                    "Hiding acknowledged and snoozed items".into()
                };
            }
            KeyCode::Char('u') => return self.attention_undo(),
            KeyCode::Char(action @ ('a' | 'z' | 'Z')) => {
                let Some((at, Row::Need(i))) = cursor.map(|at| (at, rows[at])) else {
                    self.notice = "Select an item to acknowledge or snooze".into();
                    return vec![];
                };
                let need = &view.needs[i];
                let effects =
                    self.attention_apply(&need.key, need.when_ms.unwrap_or(0), &need.title, action);
                // Keep the cursor in place: on the row that moved up, or past a row that stays.
                let view = self.needs_view();
                let rows = view.rows(self.now, self.attention.older_open);
                let from = at + usize::from(self.attention.show_hidden);
                let next = (from..rows.len())
                    .find(|i| selectable(&rows[*i]))
                    .or_else(|| rows.iter().rposition(selectable));
                self.needs_key = next.and_then(|i| view.row_key(rows[i])).map(str::to_owned);
                self.selection_at = self.now;
                return effects;
            }
            _ => {}
        }
        vec![]
    }
}

fn selectable(row: &Row) -> bool {
    !matches!(row, Row::Heading(..))
}
// Preserve room for the attention list before adding the optional source breakdown.
fn list_end(height: u16, sources: usize) -> u16 {
    let available = height.saturating_sub(sources as u16 + 1);
    if height >= 14 && available >= 7 {
        available
    } else {
        height
    }
}

/// Draw a Fleet strip; an acknowledged or snoozed row shows that reason and is dimmed.
pub(crate) fn fleet_strip(frame: &mut Frame<'_>, area: Rect, strip: w::Strip<'_>, app: &App) {
    let shown = app.fleet_row(strip.item);
    let set_aside = matches!(shown, Cow::Owned(_));
    let draw = if area.height > 1 { w::card } else { w::strip };
    draw(
        frame,
        area,
        w::Strip {
            item: &shown,
            ..strip
        },
        &app.theme,
    );
    if set_aside {
        frame
            .buffer_mut()
            .set_style(area, Style::default().add_modifier(Modifier::DIM));
    }
}

/// Render the Needs you screen into the inset body area.
pub(crate) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    map: &mut crate::pointer::Map,
) -> Option<Row> {
    let t = &app.theme;
    let view = app.needs_view();
    let rows = view.rows(app.now, app.attention.older_open);
    let total = view.total();
    let mut label = if total == 0 {
        "Needs you".to_string()
    } else {
        format!("Needs you / {total}, newest first")
    };
    if view.hidden > 0 {
        label.push_str(&format!(
            "  ({} acked or snoozed, {})",
            view.hidden,
            if app.attention.show_hidden {
                "shown"
            } else {
                "A shows"
            }
        ));
    }
    w::rule(frame, area, 0, &label, t);
    let complete = view.complete();
    // The title already shows the count. Reserve this line for source coverage.
    let sources = view.observations.len();
    let coverage = if sources == 0 {
        "No fleet sources enabled".to_owned()
    } else if complete {
        format!("Sources checked  {sources}/{sources}")
    } else {
        let checked = view
            .observations
            .iter()
            .filter(|(_, o)| o.complete())
            .count();
        format!("Incomplete coverage  {checked}/{sources} sources checked   s details")
    };
    w::line(
        frame,
        area,
        1,
        Line::styled(
            t.fit(&coverage, area.width as usize),
            if complete {
                t.dim()
            } else {
                t.state(ItemState::Failed)
            },
        ),
    );
    map.add(
        crate::controls::row(area, 1),
        crate::pointer::Action::key(KeyCode::Char('s')),
    );
    let list_end = list_end(area.height, view.observations.len());
    let current = if rows.is_empty() {
        w::empty(
            frame,
            Rect::new(
                area.x,
                area.y + 3,
                area.width,
                list_end.saturating_sub(3).min(2),
            ),
            if !complete {
                "Absence of rows is not evidence: some sources were not fully observed."
            } else if view.hidden > 0 {
                "Nothing is waiting on you; the rest is acknowledged or snoozed.  A shows  1 fleet"
            } else {
                "Nothing is waiting on you.  1 fleet"
            },
            t,
        );
        None
    } else {
        list(frame, area, list_end, &view, &rows, app, map)
    };
    if list_end < area.height {
        let top = list_end;
        w::rule(frame, area, top, "Sources", t);
        for (i, (source, observation)) in view.observations.iter().enumerate() {
            let style = match observation {
                Observation::Observed { skipped: 0, .. } => t.dim(),
                Observation::Observed { .. } | Observation::Pending => t.state(ItemState::Waiting),
                Observation::Unavailable { .. } => t.state(ItemState::Failed),
            };
            w::line(
                frame,
                area,
                top + 1 + i as u16,
                Line::styled(
                    t.fit(
                        &format!(
                            "{:<8} {}",
                            source.label(),
                            view.observation(*source, observation, app.now)
                        ),
                        area.width as usize,
                    ),
                    style,
                ),
            );
        }
    }
    current
}

fn list(
    frame: &mut Frame<'_>,
    area: Rect,
    end: u16,
    view: &NeedsView,
    rows: &[Row],
    app: &App,
    map: &mut crate::pointer::Map,
) -> Option<Row> {
    let t = &app.theme;
    const AGE: usize = 8;
    const SOURCE: usize = 16;
    let rest = (area.width as usize).saturating_sub(2 + AGE + 2 + SOURCE + 2 + 2);
    let title_width = (rest * 2 / 5).max(1);
    let reason_width = rest.saturating_sub(title_width).max(1);
    // A second line keeps long titles and reasons legible without hiding another item.
    // In the history view keep the snooze/ack status beside each title.
    let cards = !app.attention.show_hidden
        && rows.len() + rows.iter().filter(|r| matches!(r, Row::Need(_))).count()
            <= usize::from(end.saturating_sub(4));
    if !cards {
        w::line(
            frame,
            area,
            3,
            Line::styled(
                format!(
                    "  {}  {}  {}  {}",
                    t.pad("AGE", AGE, false),
                    t.pad("SOURCE", SOURCE, false),
                    t.pad("TITLE", title_width, false),
                    t.pad("REASON", reason_width, false)
                ),
                t.dim(),
            ),
        );
    }
    let mut y = if cards { 3 } else { 4 };
    let capacity = usize::from(end.saturating_sub(y + 1).max(1));
    let selected = app.needs_cursor(view, rows);
    let offset = selected.unwrap_or(0).saturating_sub(capacity - 1);
    for (index, row) in rows.iter().enumerate().skip(offset).take(capacity) {
        let is_selected = Some(index) == selected;
        let style = if is_selected {
            t.selected(app.now.saturating_sub(app.selection_at))
        } else {
            t.text()
        };
        let height = if cards && matches!(row, Row::Need(_)) {
            2
        } else {
            1
        };
        let line_area = Rect::new(area.x, area.y + y, area.width, height);
        y += height;
        if let Some(key) = view.row_key(*row) {
            map.add(
                line_area,
                crate::pointer::Action::Row(index, key.to_owned()),
            );
        }
        let rail = Span::styled(
            format!("{} ", t.rail(is_selected)),
            if is_selected { t.accent() } else { t.faint() },
        );
        let need = match *row {
            Row::Heading(bucket, count) => {
                w::heading(frame, line_area, 0, bucket.label(), count, None, t);
                continue;
            }
            Row::Older { count, open } => {
                frame.render_widget(
                    Paragraph::new(" ".repeat(area.width as usize)).style(style),
                    line_area,
                );
                let text = format!(
                    "{}  {count}  (enter to {})",
                    Bucket::Older.label().to_uppercase(),
                    if open { "collapse" } else { "expand" }
                );
                w::line(
                    frame,
                    line_area,
                    0,
                    Line::from(vec![
                        rail,
                        Span::styled(
                            t.fit(&text, (area.width as usize).saturating_sub(2)),
                            if is_selected {
                                style.add_modifier(Modifier::BOLD)
                            } else {
                                t.dim()
                            },
                        ),
                    ])
                    .style(style),
                );
                w::background(frame, line_area, style);
                continue;
            }
            Row::Need(i) => &view.needs[i],
        };
        frame.render_widget(
            Paragraph::new(" ".repeat(area.width as usize)).style(style),
            line_area,
        );
        let source = if need.stale {
            format!("{} (stale)", theme::source_name(need.source))
        } else {
            theme::source_name(need.source).to_string()
        };
        // An acknowledged or snoozed row shows that as its reason, in dim text.
        let (reason, reason_style) = match need.hidden {
            Some(hidden) => (hidden.label(), t.dim()),
            None if need.explicit_reason => (need.reason.clone(), t.state(ItemState::NeedsYou)),
            None => (need.reason.clone(), t.dim()),
        };
        let title_style = if need.hidden.is_some() {
            t.dim()
        } else if is_selected {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        };
        let source_style = if need.stale && need.hidden.is_none() {
            t.state(ItemState::Waiting)
        } else {
            t.dim()
        };
        if cards {
            let card = if is_selected { style } else { t.panel() };
            let width = area.width as usize;
            frame.buffer_mut().set_style(line_area, card);
            w::line(
                frame,
                line_area,
                0,
                Line::from(vec![
                    rail.clone(),
                    Span::styled(t.pad(&need.title, width - AGE - 4, false), title_style),
                    Span::styled(
                        format!("  {}", t.pad(&when(need.when_ms, app.now), AGE, true)),
                        t.dim(),
                    ),
                ])
                .style(card),
            );
            w::line(
                frame,
                line_area,
                1,
                Line::from(vec![
                    rail,
                    Span::styled(t.pad(&source, SOURCE, false), source_style),
                    Span::styled(
                        format!("  {}", t.fit(&reason, width - SOURCE - 4)),
                        reason_style,
                    ),
                ])
                .style(card),
            );
            w::background(frame, crate::controls::row(line_area, 1), card);
        } else {
            w::line(
                frame,
                line_area,
                0,
                Line::from(vec![
                    rail,
                    Span::styled(
                        format!("{}  ", t.pad(&when(need.when_ms, app.now), AGE, false)),
                        t.dim(),
                    ),
                    Span::styled(format!("{}  ", t.pad(&source, SOURCE, false)), source_style),
                    Span::styled(
                        format!("{}  ", t.pad(&need.title, title_width, false)),
                        title_style,
                    ),
                    Span::styled(t.pad(&reason, reason_width, false), reason_style),
                ])
                .style(style),
            );
        }
        if need.hidden.is_some() {
            frame
                .buffer_mut()
                .set_style(line_area, Style::default().add_modifier(Modifier::DIM));
        }
        w::background(frame, line_area, style);
    }
    if view.omitted > 0 && end > 4 {
        w::line(
            frame,
            area,
            end.saturating_sub(1),
            Line::styled(format!("... and {} more", view.omitted), t.dim()),
        );
    }
    selected.map(|i| rows[i])
}

/// The header tab `5 Needs you <count>`, shortened to `5 Needs <count>` when the row is tight.
pub(crate) fn tab_label(count: usize, width: u16, used: u16) -> String {
    // Four tabs of 40 columns precede this one; from 80 columns the clock takes ten at the right.
    let room = width.saturating_sub(used + 40 + if width >= 78 { 10 } else { 0 });
    let full = format!("5 Needs you {count}");
    if full.len() as u16 <= room {
        full
    } else {
        format!("5 Needs {count}")
    }
}
