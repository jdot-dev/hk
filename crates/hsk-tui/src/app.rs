use crate::composer::SpecRequest;
use crate::{
    Config,
    config::RouteSetting,
    dispatch::{Launch, Target},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hsk_plan::{DagDraft, DraftNode, PlanContext, SpecDefaults, SuggestedCost};
use hsk_sources::{
    FleetItem, ItemState, SourceKind, SourceSnapshot,
    profiles::ProfileEntry,
    retrieval::Snippet,
    routes::{Cost, Route},
    skills::SkillRef,
};
use hsk_types::{ModelRoute, TaskSpec, ToolName};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Source {
    Runs,
    Tmux,
    Kanban,
    Codex,
    Claude,
    Hermes,
    Omp,
    Dags,
    Cron,
    LocalAi,
    Routes,
    Profiles,
    Skills,
    Boards,
}
impl Source {
    pub(crate) const ALL: [Self; 14] = [
        Self::Runs,
        Self::Tmux,
        Self::Kanban,
        Self::Codex,
        Self::Claude,
        Self::Hermes,
        Self::Omp,
        Self::Dags,
        Self::Routes,
        Self::Profiles,
        Self::Skills,
        Self::Boards,
        // Last: tests share one ordered fake HTTP queue, and routes must see its response first.
        Self::Cron,
        Self::LocalAi,
    ];
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Runs => "runs",
            Self::Tmux => "tmux",
            Self::Kanban => "kanban",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Hermes => "hermes",
            Self::Omp => "omp",
            Self::Dags => "dags",
            Self::Cron => "cron",
            Self::LocalAi => "local_ai",
            Self::Routes => "routes",
            Self::Profiles => "profiles",
            Self::Skills => "skills",
            Self::Boards => "boards",
        }
    }
    /// Sources whose degraded refresh carries fresh partial rows rather than retained stale rows:
    /// cron without execution history, or local inference with llama-swap down (no rows).
    pub(crate) fn partial(self) -> bool {
        matches!(self, Self::Cron | Self::LocalAi)
    }
    pub(crate) fn of(kind: SourceKind) -> Self {
        match kind {
            SourceKind::HskRun | SourceKind::HskTask => Self::Runs,
            SourceKind::Tmux => Self::Tmux,
            SourceKind::Kanban => Self::Kanban,
            SourceKind::Codex => Self::Codex,
            SourceKind::Claude => Self::Claude,
            SourceKind::Hermes => Self::Hermes,
            SourceKind::Omp => Self::Omp,
            SourceKind::OmhDag => Self::Dags,
            SourceKind::Cron => Self::Cron,
            SourceKind::LocalAi => Self::LocalAi,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screen {
    Fleet,
    Compose,
    Catalogs,
    Runs,
    /// Explicit owner-attention evidence across sources (`crate::needs`).
    NeedsYou,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Judge,
    Intent,
    Workdir,
    Target,
    Route,
    Provider,
    Query,
    Collection,
    Snippets,
    Skills,
    Prompt,
    Models,
}
impl Field {
    pub(crate) fn is_text(self) -> bool {
        matches!(
            self,
            Self::Intent | Self::Workdir | Self::Query | Self::Collection | Self::Prompt
        )
    }
    const ALL: [Self; 12] = [
        Self::Intent,
        Self::Workdir,
        Self::Target,
        Self::Route,
        Self::Provider,
        Self::Judge,
        Self::Query,
        Self::Collection,
        Self::Snippets,
        Self::Skills,
        Self::Prompt,
        Self::Models,
    ];
    pub(crate) fn next(self, backwards: bool) -> Self {
        let i = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(i + if backwards { Self::ALL.len() - 1 } else { 1 }) % Self::ALL.len()]
    }
}
#[derive(Clone)]
pub(crate) struct Hit {
    pub(crate) snippet: Snippet,
    pub(crate) collection: String,
    pub(crate) checked: bool,
}
pub(crate) struct Compose {
    pub(crate) intent: String,
    pub(crate) workdir: String,
    pub(crate) target: Target,
    pub(crate) picker: Option<Target>,
    pub(crate) route: String,
    pub(crate) provider: String,
    pub(crate) query: String,
    pub(crate) collection: String,
    pub(crate) hits: Vec<Hit>,
    pub(crate) skills: BTreeSet<String>,
    pub(crate) draft: Option<DagDraft>,
    pub(crate) generated: String,
    pub(crate) field: Field,
    /// A byte boundary in the focused text field. None follows the end.
    pub(crate) caret: Option<usize>,
    pub(crate) anchor: Option<usize>,
    /// F7 gives the preview the entire body, even on a small terminal.
    pub(crate) expanded: bool,
    pub(crate) cursor: usize,
    pub(crate) node: usize,
    pub(crate) preview: Option<String>,
    pub(crate) preview_open: bool,
    pub(crate) scroll: u16,
    pub(crate) busy: Option<(u64, &'static str)>,
}
#[derive(Default)]
pub(crate) struct Detail {
    pub(crate) accepted: Option<bool>,
    pub(crate) checks: Vec<hsk_types::CheckResult>,
    pub(crate) multiple_models: bool,
    pub(crate) activity: String,
    pub(crate) evidence: String,
    pub(crate) facts: BTreeMap<String, String>,
    pub(crate) graph: Vec<crate::graph::Node>,
    pub(crate) event_times: Vec<u64>,
    pub(crate) model_mismatch: bool,
}
#[derive(Clone)]
pub(crate) struct RunRow {
    pub(crate) key: String,
    pub(crate) dir: PathBuf,
    pub(crate) title: String,
    pub(crate) state: ItemState,
    pub(crate) started: String,
    pub(crate) counts: RunCounts,
}
// Cache only the counters for visible tasks, never ledger errors or model metadata.
#[derive(Clone, Default)]
pub(crate) struct RunCounts {
    pub(crate) tasks: u32,
    pub(crate) completed: u32,
    pub(crate) running: usize,
    pub(crate) blocked: u32,
    pub(crate) done: u32,
    pub(crate) failed: u32,
    pub(crate) cancelled: u32,
    pub(crate) timed_out: u32,
    pub(crate) budget_exceeded: u32,
    pub(crate) max_turns: u32,
    pub(crate) accepted: u32,
    pub(crate) not_accepted: u32,
    pub(crate) inconclusive: u32,
    pub(crate) wall_ms: u64,
    pub(crate) finished: bool,
}
pub(crate) struct RunFocus {
    key: String,
    previous_filter: String,
    previous_group: Option<Source>,
    previous_key: Option<String>,
}
pub(crate) enum Snapshot {
    Fleet(SourceSnapshot),
    Routes(SourceSnapshot<Route>),
    Profiles(SourceSnapshot<ProfileEntry>),
    Skills(SourceSnapshot<SkillRef>),
    Boards(SourceSnapshot<String>),
}
pub(crate) enum ModelResult {
    Prompt(String),
    Dag(DagDraft),
}
#[derive(Clone)]
pub(crate) enum PreparePurpose {
    Preview,
    Confirm {
        target: Target,
        count: usize,
        collections: String,
    },
}
pub(crate) enum Msg {
    BoardsSaved(Vec<String>, Result<(), String>),
    Pricing(crate::catalogs::Pricing),
    ProfileDetails(BTreeMap<String, Result<hsk_hermes::profile::ProfileConfig, String>>),
    RouteSaved(RouteSetting, String, Result<(), String>),
    Probed(hsk_sources::routes::ProbeResult),
    RequestApproval(Box<Effect>),
    Key(KeyEvent),
    Paste(String),
    Click(crate::pointer::Action),
    Tick(u64),
    Resize(u16, u16),
    Activity(BTreeMap<String, Vec<u64>>),
    Snapshot(Source, Snapshot),
    Quota(crate::quota_ui::Gauge),
    /// Latest llama-swap and GPU probe; rows arrive separately as a fleet snapshot.
    LocalAi(hsk_sources::local_ai::LocalAiSnapshot),
    Details(String, Detail),
    Runs(Vec<RunRow>),
    Retrieved(u64, String, SourceSnapshot<Snippet>),
    Planned(u64, Result<ModelResult, String>),
    /// Route record of a successful planning job, sent just before its `Planned`.
    PlanRoute(u64, hsk_plan::RouteRecord),
    DispatchCosts(u64, BTreeMap<String, Cost>),
    Prepared(u64, PreparePurpose, Result<Vec<TaskSpec>, String>),
    Launched(Result<Launch, String>),
    Notice(String),
    ErrorNotice(String),
}
pub(crate) enum Effect {
    SaveBoards(Vec<String>),
    BoardsChanged(Vec<String>),
    SaveRoute {
        setting: RouteSetting,
        route: String,
    },
    Probe(Route, bool),
    Prepare {
        id: u64,
        purpose: PreparePurpose,
        request: Box<SpecRequest>,
    },
    Refresh,
    Retrieve {
        id: u64,
        query: String,
        collection: String,
    },
    Plan {
        id: u64,
        dag: bool,
        route: Route,
        /// Validated fallback catalog entries, in attempt order.
        fallbacks: Vec<Route>,
        intent: String,
        context: PlanContext,
        approved: bool,
    },
    CancelModel,
    Details(FleetItem),
    Dispatch {
        specs: Vec<TaskSpec>,
        target: Target,
        now: u64,
        yes_paid: bool,
    },
    CancelRun(PathBuf),
    OpenTmux(String),
    /// Write one attention-state snapshot (acknowledgements and snoozes) atomically.
    SaveAttention(Box<crate::attention::Save>),
}
pub(crate) struct Confirmation {
    pub(crate) text: String,
    pub(crate) typed: String,
    pub(crate) needs_yes: bool,
    pub(crate) action: ConfirmAction,
}
pub(crate) enum ConfirmAction {
    DiscardPrompt,
    Dispatch(Vec<TaskSpec>, Target),
    Cancel(PathBuf),
    Request(Box<Effect>),
}
#[derive(Default)]
pub(crate) struct Freshness {
    pub(crate) count: usize,
    pub(crate) at: u64,
    pub(crate) error: Option<String>,
}
pub(crate) struct App {
    #[cfg(test)]
    pub(crate) refilter_count: usize,
    #[cfg(test)]
    pub(crate) parents_rebuilds: usize,
    pub(crate) dispatch_costs: BTreeMap<String, Cost>,
    pub(crate) paid_approvals: BTreeSet<String>,
    /// Refusal of the configured planning fallback chain against the live catalog.
    pub(crate) fallback_error: Option<String>,
    /// Requested route, chain and serving entry of the latest planning job.
    pub(crate) plan_route: Option<(u64, hsk_plan::RouteRecord)>,
    /// Notice text drawn in the "needs you" colour (a fallback served the request).
    pub(crate) notice_attention: Option<String>,
    probe_inflight: BTreeSet<String>,
    pub(crate) pricing: crate::catalogs::Pricing,
    pub(crate) profile_details:
        BTreeMap<String, Result<hsk_hermes::profile::ProfileConfig, String>>,
    pub(crate) route_setting: Option<RouteSetting>,
    pub(crate) route_errors: BTreeMap<RouteSetting, String>,
    pub(crate) probes: BTreeMap<String, hsk_sources::routes::ProbeResult>,
    pub(crate) theme: crate::theme::Theme,
    pub(crate) host: String,
    pub(crate) activity: BTreeMap<String, Vec<u64>>,
    pub(crate) graph_scroll: u16,
    pub(crate) fleet_scroll: usize,
    pub(crate) catalog_scroll: usize,
    pub(crate) run_scroll: usize,
    pub(crate) viewport: (u16, u16),
    pub(crate) selection_at: u64,
    pub(crate) notice_at: u64,
    pub(crate) notice_error: bool,
    pub(crate) busy_at: u64,
    detail_key: Option<String>,
    detail_requested_at: u64,
    parents: BTreeMap<String, (ItemState, u64)>,
    pub(crate) config: Config,
    pub(crate) screen: Screen,
    pub(crate) fleet: BTreeMap<Source, Vec<FleetItem>>,
    pub(crate) fleet_cards: bool,
    pub(crate) visible: Vec<FleetItem>,
    pub(crate) selected: usize,
    pub(crate) filter: String,
    pub(crate) filtering: bool,
    pub(crate) group: Option<Source>,
    pub(crate) freshness: BTreeMap<Source, Freshness>,
    /// Unreadable records skipped by each source's latest successful refresh.
    pub(crate) skipped: BTreeMap<Source, u32>,
    /// Selected Needs you row, tracked by key so refreshes and reordering keep it.
    pub(crate) needs_key: Option<String>,
    /// Acknowledged and snoozed attention items (`crate::attention`).
    pub(crate) attention: crate::attention::Attention,
    pub(crate) quota: crate::quota_ui::Gauge,
    /// Latest local inference probe (models plus GPUs), if the source is enabled.
    pub(crate) local_ai: Option<hsk_sources::local_ai::LocalAiSnapshot>,
    pub(crate) routes: Vec<Route>,
    pub(crate) route_indices: Vec<usize>,
    pub(crate) catalog_query: String,
    pub(crate) catalog: usize,
    pub(crate) catalog_selected: usize,
    pub(crate) profiles: Vec<ProfileEntry>,
    pub(crate) skills: Vec<SkillRef>,
    pub(crate) boards: Vec<String>,
    pub(crate) boards_saving: bool,
    pub(crate) compose: Compose,
    pub(crate) editing: bool,
    pub(crate) confirmation: Option<Confirmation>,
    pub(crate) help: bool,
    pub(crate) source_status: bool,
    pub(crate) overlay_scroll: usize,
    pub(crate) quit: bool,
    pub(crate) now: u64,
    pub(crate) notice: String,
    pub(crate) detail: Detail,
    pub(crate) runs: Vec<RunRow>,
    pub(crate) run_query: String,
    pub(crate) run_indices: Vec<usize>,
    pub(crate) run_focus: Option<RunFocus>,
    pub(crate) run_selected: usize,
    next_job: u64,
}
impl App {
    pub(crate) fn new(mut config: Config, workdir: PathBuf, now: u64) -> Self {
        let mut route_errors = BTreeMap::new();
        for setting in RouteSetting::ALL {
            let id = setting.get(&config).to_owned();
            if !id.is_empty() && !hsk_sources::routes::valid_model_id(&id) {
                route_errors.insert(
                    setting,
                    format!("{} = {:?} is not a model id", setting.name(), id),
                );
                setting.set(&mut config, String::new());
            }
        }
        let notice = if route_errors.is_empty() {
            String::new()
        } else {
            format!(
                "Invalid configured route: {}",
                route_errors
                    .values()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        };
        let compose = Compose {
            intent: String::new(),
            workdir: workdir.to_string_lossy().into_owned(),
            target: Target::Leaf,
            picker: None,
            route: config.leaf_route.clone(),
            provider: String::new(),
            query: String::new(),
            collection: config
                .sources
                .retrieval_collection
                .clone()
                .unwrap_or_default(),
            hits: vec![],
            skills: BTreeSet::new(),
            draft: None,
            generated: String::new(),
            field: Field::Intent,
            caret: None,
            anchor: None,
            expanded: false,
            cursor: 0,
            node: 0,
            preview: None,
            preview_open: false,
            scroll: 0,
            busy: None,
        };
        Self {
            #[cfg(test)]
            refilter_count: 0,
            #[cfg(test)]
            parents_rebuilds: 0,
            dispatch_costs: BTreeMap::new(),
            paid_approvals: BTreeSet::new(),
            fallback_error: None,
            plan_route: None,
            notice_attention: None,
            probe_inflight: BTreeSet::new(),
            pricing: Default::default(),
            profile_details: Default::default(),
            route_setting: None,
            route_errors,
            probes: BTreeMap::new(),
            theme: crate::theme::Theme::new(&config),
            host: config.runtime.hostname.clone(),
            activity: BTreeMap::new(),
            graph_scroll: 0,
            fleet_scroll: 0,
            catalog_scroll: 0,
            run_scroll: 0,
            viewport: (120, 36),
            selection_at: now.saturating_sub(150),
            notice_at: now,
            notice_error: !notice.is_empty(),
            busy_at: now,
            detail_key: None,
            detail_requested_at: 0,
            parents: BTreeMap::new(),
            config,
            screen: Screen::Fleet,
            fleet: BTreeMap::new(),
            fleet_cards: true,
            visible: vec![],
            selected: 0,
            filter: String::new(),
            filtering: false,
            group: None,
            freshness: BTreeMap::new(),
            skipped: BTreeMap::new(),
            needs_key: None,
            attention: Default::default(),
            quota: Default::default(),
            local_ai: None,
            routes: vec![],
            route_indices: vec![],
            catalog_query: String::new(),
            catalog: 0,
            catalog_selected: 0,
            profiles: vec![],
            skills: vec![],
            boards: vec![],
            boards_saving: false,
            compose,
            editing: false,
            confirmation: None,
            help: false,
            source_status: false,
            overlay_scroll: 0,
            quit: false,
            now,
            notice,
            detail: Detail::default(),
            runs: vec![],
            run_query: String::new(),
            run_indices: vec![],
            run_focus: None,
            run_selected: 0,
            next_job: 0,
        }
    }
    pub(crate) fn update(&mut self, msg: Msg) -> Vec<Effect> {
        let mut error = matches!(
            &msg,
            Msg::Planned(_, Err(_))
                | Msg::Prepared(_, _, Err(_))
                | Msg::Launched(Err(_))
                | Msg::ErrorNotice(_)
                | Msg::RouteSaved(_, _, Err(_))
                | Msg::BoardsSaved(_, Err(_))
        ) || matches!(&msg, Msg::Retrieved(_, _, s) if s.error.is_some());
        let notice_message = matches!(
            &msg,
            Msg::Notice(_) | Msg::ErrorNotice(_) | Msg::Launched(_)
        );
        let notice = self.notice.clone();
        let previous_error = self.notice_error;
        let dismiss = matches!(&msg, Msg::Key(key) | Msg::Click(crate::pointer::Action::Key(key)) if key.code==KeyCode::Esc);
        let refresh = matches!(&msg, Msg::Snapshot(..));
        let catalog_key = refresh
            .then(|| self.catalog_key(self.catalog_selected))
            .flatten();
        let catalog_top = refresh
            .then(|| self.catalog_key(self.catalog_scroll))
            .flatten();
        let run_top = matches!(&msg, Msg::Runs(_))
            .then(|| self.run_at(self.run_scroll).map(|r| r.key.clone()))
            .flatten();
        let selected = self.visible.get(self.selected).map(|i| i.key.clone());
        let selected_catalog = self.catalog_key(self.catalog_selected);
        let selected_run = self.run_at(self.run_selected).map(|r| r.key.clone());
        let busy = self.compose.busy;
        let effects = self.update_inner(msg);
        if !self.help && !self.source_status && self.confirmation.is_none() {
            self.overlay_scroll = 0;
        }
        error |=
            !self.route_errors.is_empty() && self.notice.starts_with("Invalid configured route");
        error |= self.fallback_error.as_ref() == Some(&self.notice);
        if previous_error && !dismiss && !error {
            self.notice = notice.clone();
            self.notice_error = true;
        }
        if let Some(index) = catalog_key.and_then(|key| {
            (0..self.catalog_len()).find(|i| self.catalog_key(*i).as_ref() == Some(&key))
        }) {
            self.catalog_selected = index;
        }
        if let Some(index) = catalog_top.and_then(|key| {
            (0..self.catalog_len()).find(|i| self.catalog_key(*i).as_ref() == Some(&key))
        }) {
            self.catalog_scroll = index;
        }
        if let Some(index) = run_top.and_then(|key| self.run_position(&key)) {
            self.run_scroll = index;
        }
        if (self.notice != notice || notice_message) && !self.notice.is_empty() {
            self.notice_at = self.now;
            self.notice_error = error || (previous_error && !dismiss);
        }
        if error && !self.notice.is_empty() {
            self.notice_at = self.now;
            self.notice_error = true;
        }
        if busy != self.compose.busy && self.compose.busy.is_some() {
            self.busy_at = self.now;
        }
        if selected != self.visible.get(self.selected).map(|i| i.key.clone()) {
            self.selection_at = self.now;
            self.graph_scroll = 0;
        }
        if (self.screen == Screen::Catalogs
            && selected_catalog != self.catalog_key(self.catalog_selected))
            || (self.screen == Screen::Runs
                && selected_run != self.run_at(self.run_selected).map(|r| r.key.clone()))
        {
            self.selection_at = self.now;
        }
        self.keep_visible();
        effects
    }
    pub(crate) fn catalog_key(&self, index: usize) -> Option<String> {
        match self.catalog {
            0 => self
                .route_indices
                .get(index)
                .map(|i| self.routes[*i].id.clone()),
            1 => self.filtered_profiles().get(index).map(|p| p.name.clone()),
            3 => self.filtered_boards().get(index).map(|b| (*b).clone()),
            _ => self.filtered_skills().get(index).map(|s| s.name.clone()),
        }
    }
    fn graph_limit(&self) -> u16 {
        let width = if self.viewport.0 < crate::theme::NARROW {
            self.viewport.0.saturating_sub(2)
        } else {
            self.viewport
                .0
                .saturating_sub(crate::theme::list_width(self.viewport.0) + 4)
        };
        let width = width.saturating_sub(u16::from(self.screen == Screen::Fleet));
        let nodes = if self.screen == Screen::Compose {
            self.compose
                .draft
                .as_ref()
                .map(|d| {
                    d.nodes
                        .iter()
                        .map(|n| crate::graph::Node {
                            id: n.id.clone(),
                            depends: n.depends_on.clone(),
                            state: ItemState::Waiting,
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            self.detail.graph.clone()
        };
        crate::graph::layout(&nodes).width.saturating_sub(width)
    }
    fn list_height(&self) -> u16 {
        let body = self.viewport.1.saturating_sub(6);
        if self.viewport.0 < crate::theme::NARROW {
            body / 2
        } else {
            body
        }
    }
    pub(crate) fn fleet_row_height(&self, height: u16) -> u16 {
        if self.fleet_cards && height >= 8 {
            2
        } else {
            1
        }
    }
    fn keep_visible(&mut self) {
        let body = self.viewport.1.saturating_sub(6);
        let height = self.list_height();
        // A jump to End should inspect at most one viewport, even on a very large fleet.
        self.fleet_scroll = self.fleet_scroll.clamp(
            self.selected.saturating_sub(usize::from(height)),
            self.selected,
        );
        while self.fleet_scroll < self.selected {
            let mut rows = 1 + usize::from(crate::quota_ui::strip(self).is_some());
            let mut previous = None;
            for i in &self.visible[self.fleet_scroll..=self.selected] {
                let group = self.group_name(i);
                if previous != Some(group) {
                    rows += 1;
                }
                rows += usize::from(self.fleet_row_height(height));
                previous = Some(group);
            }
            if rows <= usize::from(height) {
                break;
            }
            self.fleet_scroll += 1;
        }
        for (selected, offset, capacity) in [
            (
                self.catalog_selected,
                &mut self.catalog_scroll,
                usize::from(height.saturating_sub(2).max(1)),
            ),
            (
                self.run_selected,
                &mut self.run_scroll,
                crate::run_ui::capacity(body),
            ),
        ] {
            *offset = (*offset).min(selected);
            if selected >= *offset + capacity {
                *offset = selected + 1 - capacity;
            }
        }
        self.run_scroll = self.run_scroll.min(
            self.run_indices
                .len()
                .saturating_sub(crate::run_ui::capacity(body)),
        );
    }
    fn update_inner(&mut self, msg: Msg) -> Vec<Effect> {
        match msg {
            Msg::Pricing(pricing) => self.pricing = pricing,
            Msg::ProfileDetails(details) => self.profile_details = details,
            Msg::RequestApproval(effect) => {
                self.compose.busy = None;
                if let Effect::Probe(route, _) = effect.as_ref() {
                    self.probe_inflight.remove(&route.id);
                }
                return self.gate_request(*effect, false);
            }
            Msg::Probed(result) => {
                self.probe_inflight.remove(&result.id);
                self.probes.insert(result.id.clone(), result);
            }
            Msg::BoardsSaved(boards, result) => {
                self.boards_saving = false;
                match result {
                    Ok(()) => {
                        self.config.sources.boards = boards.clone();
                        if let Some(items) = self.fleet.get_mut(&Source::Kanban) {
                            items.retain(|i| {
                                boards
                                    .iter()
                                    .any(|b| i.key.starts_with(&format!("kanban:{b}:")))
                            });
                        }
                        self.refilter();
                        self.notice = "Saved board selection".into();
                        return vec![Effect::BoardsChanged(boards)];
                    }
                    Err(e) => self.notice = e,
                }
            }
            Msg::RouteSaved(setting, id, result) => match result {
                Ok(()) => {
                    setting.set(&mut self.config, id.clone());
                    self.route_errors.remove(&setting);
                    if setting == RouteSetting::Leaf {
                        self.compose.route = id;
                    }
                    if matches!(
                        setting,
                        RouteSetting::Leaf
                            | RouteSetting::Free
                            | RouteSetting::Local
                            | RouteSetting::Paid
                    ) && self.compose.field != Field::Models
                        && matches!(self.compose.target, Target::Hermes { .. })
                    {
                        self.compose.provider = "catalog".into();
                    }
                    self.route_setting = None;
                    self.invalidate_preview();
                    self.notice =
                        format!("Saved {}; repeat the action to continue", setting.name());
                    self.screen = Screen::Compose;
                }
                Err(e) => self.notice = e,
            },
            Msg::Key(key) => return self.key(key),
            Msg::Paste(text) => return self.paste(&text),
            Msg::Click(action) => return self.click(action),
            Msg::Tick(now) => {
                let second = now / 1000 != self.now / 1000;
                self.now = now;
                if second {
                    self.refilter();
                }
                if !self.notice_error
                    && !self.notice_is_attention()
                    && now.saturating_sub(self.notice_at) >= 2000
                {
                    self.notice.clear();
                }
                if second {
                    return self.selected_effect();
                }
            }
            Msg::Resize(w, h) => self.viewport = (w, h),
            Msg::Activity(activity) => {
                let selected = self.visible.get(self.selected).map(|i| &i.key);
                self.activity.retain(|key, _| {
                    !key.contains(":task:") || activity.contains_key(key) || selected == Some(key)
                });
                self.activity.extend(activity);
            }
            Msg::Quota(quota) => self.quota = quota,
            Msg::LocalAi(mut snapshot) => {
                let policy = hsk_sources::Visibility::new(&self.config.sources);
                policy.retain(&mut snapshot.items);
                snapshot
                    .running_models
                    .retain(|m| !policy.is_private(&m.name));
                self.local_ai = Some(snapshot);
            }
            Msg::Runs(rows) => {
                let key = self.run_at(self.run_selected).map(|r| r.key.clone());
                self.runs = rows;
                self.filter_runs();
                if let Some(index) = key.and_then(|k| self.run_position(&k)) {
                    self.run_selected = index;
                }
            }
            Msg::Details(key, mut detail) => {
                if self
                    .visible
                    .get(self.selected)
                    .is_some_and(|i| i.key == key)
                {
                    if !detail.event_times.is_empty() {
                        self.activity
                            .entry(key.clone())
                            .or_insert_with(|| detail.event_times.clone());
                    }
                    let root = key.split(":node:").next().unwrap_or(&key);
                    for node in &mut detail.graph {
                        if let Some(item) = self.fleet.values().flatten().find(|i| {
                            i.key == format!("{root}:node:{}", node.id)
                                || i.key == format!("{root}:task:{}", node.id)
                        }) {
                            node.state = item.state;
                        }
                    }
                    self.detail_key = Some(key);
                    self.detail = detail;
                }
            }
            Msg::Notice(text) | Msg::ErrorNotice(text) => self.notice = text,
            Msg::Launched(result) => {
                self.compose.busy = None;
                self.notice = match result {
                    Ok(l) => format!("Launched {}", l.run_dir.display()),
                    Err(e) => e,
                };
            }
            Msg::DispatchCosts(id, costs) => {
                if self.compose.busy.is_some_and(|(current, _)| current == id) {
                    self.dispatch_costs = costs;
                }
            }
            Msg::Prepared(id, purpose, result) => {
                if self.compose.busy.is_some_and(|(current, _)| current == id) {
                    self.compose.busy = None;
                    match result {
                        Ok(specs) => match purpose {
                            PreparePurpose::Preview => match serde_json::to_string_pretty(&specs) {
                                Ok(json) => {
                                    self.compose.preview = Some(json);
                                    self.compose.scroll = 0;
                                    if self.compose.preview_open
                                        && self.viewport.0 < crate::theme::NARROW
                                    {
                                        self.compose.expanded = true;
                                    }
                                }
                                Err(e) => self.notice = e.to_string(),
                            },
                            PreparePurpose::Confirm {
                                target,
                                count,
                                collections,
                            } => self.confirm(specs, target, count, collections),
                        },
                        Err(error) => {
                            self.invalidate_preview();
                            self.notice = error;
                        }
                    }
                }
            }
            Msg::PlanRoute(id, record) => {
                if self.compose.busy.is_some_and(|(current, _)| current == id) {
                    self.plan_route = Some((id, record));
                }
            }
            Msg::Planned(id, result) => {
                if self.compose.busy.is_some_and(|(current, _)| current == id) {
                    self.compose.busy = None;
                    // A fallback serving the request is never silent.
                    if result.is_ok()
                        && let Some(notice) = self
                            .plan_route
                            .as_ref()
                            .filter(|(job, _)| *job == id)
                            .and_then(|(_, record)| record.fallback_notice())
                    {
                        self.notice = notice.clone();
                        self.notice_attention = Some(notice);
                    }
                    match result {
                        Ok(ModelResult::Prompt(prompt)) => {
                            self.focus_field(Field::Prompt, false);
                            self.invalidate_preview();
                            self.compose.generated = prompt;
                            self.compose.draft = None;
                            self.compose.node = 0;
                        }
                        Ok(ModelResult::Dag(draft)) => {
                            self.focus_field(Field::Prompt, false);
                            self.invalidate_preview();
                            self.compose.draft = Some(draft);
                            self.graph_scroll = 0;
                            self.compose.node = 0;
                            return self.prepare(false);
                        }
                        Err(e) => self.notice = e,
                    }
                }
            }
            Msg::Retrieved(id, collection, mut result) => {
                let policy = hsk_sources::Visibility::new(&self.config.sources);
                if policy.is_private(&collection) {
                    result.items.clear();
                } else {
                    result.items.retain(|hit| {
                        !policy.is_private(&hit.file) && !policy.is_private(&hit.docid)
                    });
                }
                if self.compose.busy.is_some_and(|(current, _)| current == id) {
                    self.compose.busy = None;
                    if let Some(e) = result.error {
                        self.notice = e;
                    } else {
                        self.compose.hits = result
                            .items
                            .into_iter()
                            .map(|snippet| Hit {
                                snippet,
                                collection: collection.clone(),
                                checked: false,
                            })
                            .collect();
                        self.focus_field(Field::Snippets, false);
                        self.compose.cursor = 0;
                        self.invalidate_preview();
                    }
                }
            }
            Msg::Snapshot(source, snapshot) => {
                // Defense in depth: the fleet, catalogs and freshness counts only ever hold
                // public rows, whoever produced the snapshot.
                let snapshot = crate::runtime::public(snapshot, &self.config.sources);
                // A failed refresh keeps the last good rows. Apply the current policy to that
                // cache too, including when the failed source has supplied no replacement rows.
                let policy = hsk_sources::Visibility::new(&self.config.sources);
                let cached_count = match &snapshot {
                    Snapshot::Fleet(s) if s.error.is_some() && !source.partial() => {
                        self.fleet.get_mut(&source).map(|rows| {
                            rows.retain(|item| {
                                if policy.allows_item(item) {
                                    return true;
                                }
                                self.activity.remove(&item.key);
                                if source == Source::Runs {
                                    self.runs.retain(|r| r.key != item.key);
                                }
                                false
                            });
                            rows.len()
                        })
                    }
                    Snapshot::Boards(s) if s.error.is_some() => {
                        self.boards.retain(|b| !policy.is_private(b));
                        Some(self.boards.len())
                    }
                    Snapshot::Profiles(s) if s.error.is_some() => {
                        self.profiles.retain(|p| policy.allows_profile(&p.name));
                        self.profile_details
                            .retain(|name, _| policy.allows_profile(name));
                        Some(self.profiles.len())
                    }
                    Snapshot::Skills(s) if s.error.is_some() => {
                        self.skills.retain(|s| {
                            !policy.is_private(&s.name) && !policy.is_private_path(&s.path)
                        });
                        Some(self.skills.len())
                    }
                    _ => None,
                };
                if source == Source::Runs && cached_count.is_some() {
                    self.filter_runs();
                }
                macro_rules! accept {
                    ($s:expr, $body:expr) => {{
                        let s = $s;
                        let last_good = self
                            .freshness
                            .get(&source)
                            .map(|f| f.at)
                            .unwrap_or(s.fetched_ms);
                        self.freshness.insert(
                            source,
                            Freshness {
                                count: cached_count.unwrap_or(s.items.len()),
                                at: if s.error.is_some() {
                                    last_good
                                } else {
                                    s.fetched_ms
                                },
                                error: s.error.clone(),
                            },
                        );
                        if s.error.is_none() || source.partial() {
                            self.skipped.insert(source, s.skipped);
                            $body(s.items);
                        }
                    }};
                }
                match snapshot {
                    Snapshot::Fleet(s) => accept!(s, |items: Vec<FleetItem>| {
                        for i in &items {
                            if i.source == SourceKind::HskTask && i.state != ItemState::Running {
                                continue;
                            }
                            let times = self.activity.entry(i.key.clone()).or_default();
                            if i.source != SourceKind::HskTask
                                && i.updated_ms > 0
                                && times.last().copied() != Some(i.updated_ms)
                            {
                                times.push(i.updated_ms);
                            }
                            times.retain(|ts| self.now.saturating_sub(*ts) < 320_000);
                        }
                        self.fleet.insert(source, items);
                    }),
                    Snapshot::Routes(s) => accept!(s, |items: Vec<Route>| {
                        let items: Vec<Route> =
                            items.into_iter().filter(Route::supports_text).collect();
                        let selected = self
                            .route_indices
                            .get(self.catalog_selected)
                            .and_then(|i| self.routes.get(*i))
                            .map(|r| r.id.clone());
                        self.probes.retain(|id, _| {
                            self.routes
                                .iter()
                                .find(|r| &r.id == id)
                                .zip(items.iter().find(|r| &r.id == id))
                                .is_some_and(|(old, new)| old.model_route() == new.model_route())
                        });
                        self.routes = items;
                        self.check_fallbacks();
                        for setting in RouteSetting::ALL {
                            let id = setting.get(&self.config).to_owned();
                            if !id.is_empty()
                                && !self
                                    .routes
                                    .iter()
                                    .any(|r| r.id == id && hsk_sources::routes::valid_model_id(&id))
                            {
                                self.route_errors.insert(
                                    setting,
                                    format!(
                                        "{} = {:?} is absent from the live catalog",
                                        setting.name(),
                                        id
                                    ),
                                );
                                setting.set(&mut self.config, String::new());
                                if setting == RouteSetting::Leaf {
                                    self.compose.route.clear();
                                }
                            }
                        }
                        if !self.route_errors.is_empty() {
                            self.notice = format!(
                                "Invalid configured route: {}",
                                self.route_errors
                                    .values()
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .join("; ")
                            );
                        }
                        if !self.compose.route.is_empty()
                            && !self.routes.iter().any(|r| r.id == self.compose.route)
                        {
                            self.compose.route.clear();
                        }
                        self.invalidate_preview();
                        self.filter_routes();
                        if let Some(index) = selected.and_then(|id| {
                            self.route_indices
                                .iter()
                                .position(|i| self.routes[*i].id == id)
                        }) {
                            self.catalog_selected = index;
                        }
                        self.filter_routes();
                    }),
                    Snapshot::Profiles(s) => accept!(s, |items: Vec<ProfileEntry>| {
                        self.profiles = items
                            .into_iter()
                            .filter(|p| {
                                !self.config.exclude_profiles.contains(&p.name)
                                    && !self.config.sources.exclude_boards.contains(&p.name)
                                    && policy.allows_profile(&p.name)
                            })
                            .collect();
                    }),
                    Snapshot::Boards(s) => accept!(s, |items| {
                        self.boards = items;
                    }),
                    Snapshot::Skills(s) => accept!(s, |items| {
                        if self.skills != items && !self.compose.skills.is_empty() {
                            self.invalidate_preview();
                        }
                        self.skills = items;
                    }),
                }
                self.refilter();
                if self
                    .visible
                    .get(self.selected)
                    .is_some_and(|i| Source::of(i.source) == source)
                    || self.detail_key != self.visible.get(self.selected).map(|i| i.key.clone())
                {
                    return self.selected_effect();
                }
            }
        }
        vec![]
    }
    pub(crate) fn run_at(&self, index: usize) -> Option<&RunRow> {
        self.run_indices.get(index).and_then(|&i| self.runs.get(i))
    }
    fn run_position(&self, key: &str) -> Option<usize> {
        self.run_indices
            .iter()
            .position(|&i| self.runs[i].key == key)
    }
    fn filter_runs(&mut self) {
        let query = self.run_query.to_lowercase();
        self.run_indices = self
            .runs
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                contains_lowercase([&row.title, " ", row.label(), " ", row.status().1], &query)
                    .then_some(i)
            })
            .collect();
        self.run_selected = self
            .run_selected
            .min(self.run_indices.len().saturating_sub(1));
    }
    pub(crate) fn focused_run_title(&self) -> Option<&str> {
        let focus = self.run_focus.as_ref()?;
        self.runs
            .iter()
            .find(|row| row.key == focus.key)
            .map(RunRow::label)
    }
    fn leave_run(&mut self) -> Vec<Effect> {
        let Some(focus) = self.run_focus.take() else {
            return vec![];
        };
        self.filter = focus.previous_filter;
        self.group = focus.previous_group;
        self.refilter();
        self.selected = self
            .visible
            .iter()
            .position(|i| Some(&i.key) == focus.previous_key.as_ref())
            .unwrap_or(0);
        self.selected_effect()
    }
    pub(crate) fn refilter(&mut self) {
        #[cfg(test)]
        {
            self.refilter_count += 1;
        }
        if !self.parents_current() {
            self.parents = self
                .fleet
                .values()
                .flatten()
                .filter(|i| i.source == SourceKind::HskRun)
                .map(|i| (i.key.clone(), (i.state, i.updated_ms)))
                .collect();
            #[cfg(test)]
            {
                self.parents_rebuilds += 1;
            }
        }
        let query = self.filter.to_lowercase();
        let key = self.visible.get(self.selected).map(|i| i.key.clone());
        // At the top, newly discovered higher-priority rows must remain visible.
        let top = (self.fleet_scroll > 0)
            .then(|| self.visible.get(self.fleet_scroll))
            .flatten()
            .map(|i| i.key.clone());
        self.visible = self
            .fleet
            .values()
            .flatten()
            .filter(|i| {
                self.run_focus.as_ref().map_or_else(
                    || self.fleet_age_visible(i),
                    |focus| i.key == focus.key || i.parent.as_ref() == Some(&focus.key),
                ) && self.group.is_none_or(|g| Source::of(i.source) == g)
                    && (self.filter.is_empty()
                        || contains_lowercase([&i.key, " ", &i.title, " ", &i.detail], &query))
            })
            .cloned()
            .collect();
        // Rows sort in heading order; membership of each heading is decided in `needs`.
        let (attention, now) = (&self.attention, self.now);
        let rank = |i: &FleetItem| -> u8 {
            crate::needs::group_rank(crate::needs::group(i, attention, now))
        };
        let recent: BTreeSet<_> = self
            .visible
            .iter()
            .filter(|i| self.needs_attention(i))
            .map(|i| i.key.clone())
            .collect();
        self.visible.sort_by(|a, b| {
            rank(a)
                .cmp(&rank(b))
                .then_with(|| recent.contains(&b.key).cmp(&recent.contains(&a.key)))
                .then(Source::of(a.source).cmp(&Source::of(b.source)))
                .then(b.updated_ms.cmp(&a.updated_ms))
                .then(a.key.cmp(&b.key))
        });
        if let Some(index) = top.and_then(|k| self.visible.iter().position(|i| i.key == k)) {
            self.fleet_scroll = index;
        }
        self.selected = key
            .and_then(|k| self.visible.iter().position(|i| i.key == k))
            .unwrap_or(self.selected.min(self.visible.len().saturating_sub(1)));
    }
    /// True when `parents` already mirrors every HskRun row in the fleet; checked without allocating.
    fn parents_current(&self) -> bool {
        let mut runs = 0;
        for i in self
            .fleet
            .values()
            .flatten()
            .filter(|i| i.source == SourceKind::HskRun)
        {
            runs += 1;
            if self.parents.get(&i.key) != Some(&(i.state, i.updated_ms)) {
                return false;
            }
        }
        runs == self.parents.len()
    }
    pub(crate) fn selected_effect(&mut self) -> Vec<Effect> {
        let key = self.visible.get(self.selected).map(|i| i.key.clone());
        if self.detail_key == key && self.now.saturating_sub(self.detail_requested_at) < 1000 {
            return vec![];
        }
        if self.detail_key != key {
            self.detail = Detail::default();
            self.detail_key = key;
        }
        self.detail_requested_at = self.now;
        self.visible
            .get(self.selected)
            .cloned()
            .map(Effect::Details)
            .into_iter()
            .collect()
    }
    fn filter_routes(&mut self) {
        self.route_indices = (0..self.routes.len())
            .filter(|i| self.routes[*i].id.contains(&self.catalog_query))
            .collect();
        let pins = &self.config.sources.pinned_routes;
        self.route_indices.sort_by_key(|i| {
            pins.iter()
                .position(|p| p == &self.routes[*i].id)
                .unwrap_or(usize::MAX)
        });
        self.catalog_selected = self
            .catalog_selected
            .min(self.catalog_len().saturating_sub(1));
    }
    pub(crate) fn catalog_len(&self) -> usize {
        match self.catalog {
            0 => self.route_indices.len(),
            1 => self.filtered_profiles().len(),
            2 => self.filtered_skills().len(),
            _ => self.filtered_boards().len(),
        }
    }
    pub(crate) fn filtered_boards(&self) -> Vec<&String> {
        self.boards
            .iter()
            .filter(|b| b.contains(&self.catalog_query))
            .collect()
    }
    pub(crate) fn source_summary(&self, source: Source) -> String {
        let mut summary = match self.freshness.get(&source) {
            Some(f) => format!(
                "{}: {}; age {}s; error: {}",
                source.label(),
                f.count,
                self.now.saturating_sub(f.at) / 1000,
                f.error.as_deref().unwrap_or("none")
            ),
            None => format!("{}: loading; age unknown; error: none", source.label()),
        };
        if source == Source::LocalAi
            && let Some(ai) = &self.local_ai
        {
            match &ai.gpu_error {
                Some(e) => summary.push_str(&format!("; gpu unavailable: {e}")),
                None => summary.push_str(&format!(
                    "; gpus: {}{}",
                    ai.gpus.len(),
                    self.gpu_summary()
                        .map(|g| format!(" ({g})"))
                        .unwrap_or_default()
                )),
            }
        }
        if source == Source::Codex {
            summary.push_str(&format!("; {}", crate::quota_ui::summary(self)));
        }
        summary
    }
    /// Compact aggregate GPU memory and utilization from the last local inference probe.
    pub(crate) fn gpu_summary(&self) -> Option<String> {
        let gpus = &self.local_ai.as_ref()?.gpus;
        let mem: Vec<(u64, u64)> = gpus
            .iter()
            .filter_map(|g| Some((g.memory_used_mib?, g.memory_total_mib?)))
            .collect();
        let util: Vec<u32> = gpus.iter().filter_map(|g| g.utilization_pct).collect();
        let mut parts = vec![];
        if !mem.is_empty() {
            let used: u64 = mem.iter().map(|m| m.0).sum();
            let total: u64 = mem.iter().map(|m| m.1).sum();
            parts.push(format!("{}/{}G", used / 1024, total / 1024));
        }
        if !util.is_empty() {
            let max = util.iter().copied().max().unwrap_or(0);
            parts.push(format!("{max}%"));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }
    pub(crate) fn filtered_profiles(&self) -> Vec<&ProfileEntry> {
        self.profiles
            .iter()
            .filter(|p| p.name.contains(&self.catalog_query))
            .collect()
    }
    pub(crate) fn filtered_skills(&self) -> Vec<&SkillRef> {
        self.skills
            .iter()
            .filter(|s| {
                s.name.contains(&self.catalog_query) || s.description.contains(&self.catalog_query)
            })
            .collect()
    }
    pub(crate) fn cost(&self, id: &str) -> Cost {
        self.routes
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.cost)
            .unwrap_or(Cost::Unknown)
    }
    fn node_setting(node: &DraftNode) -> RouteSetting {
        match node.suggested_cost {
            SuggestedCost::Free => RouteSetting::Free,
            SuggestedCost::Local => RouteSetting::Local,
            SuggestedCost::Paid => RouteSetting::Paid,
        }
    }
    pub(crate) fn node_route(&self, node: &DraftNode) -> &str {
        Self::node_setting(node).get(&self.config)
    }
    /// The route selector changes the same cost tier used to build the current spec.
    pub(crate) fn task_setting(&self) -> RouteSetting {
        self.compose
            .draft
            .as_ref()
            .and_then(|d| d.nodes.get(self.compose.node))
            .map_or(RouteSetting::Leaf, Self::node_setting)
    }
    pub(crate) fn task_route(&self) -> &str {
        match self.task_setting() {
            RouteSetting::Leaf => &self.compose.route,
            setting => setting.get(&self.config),
        }
    }
    pub(crate) fn context(&self) -> PlanContext {
        crate::composer::context(
            PathBuf::from(&self.compose.workdir),
            &self
                .compose
                .hits
                .iter()
                .filter(|h| h.checked)
                .map(|h| h.snippet.clone())
                .collect::<Vec<_>>(),
            &self
                .skills
                .iter()
                .filter(|s| self.compose.skills.contains(&s.name))
                .cloned()
                .collect::<Vec<_>>(),
        )
    }

    #[cfg(test)]
    pub(crate) fn specs(&self) -> Result<Vec<TaskSpec>, String> {
        self.spec_request()?.build().map_err(|e| e.to_string())
    }
    fn spec_request(&self) -> Result<SpecRequest, String> {
        let prompt = if self.compose.generated.trim().is_empty() {
            &self.compose.intent
        } else {
            &self.compose.generated
        };
        let draft = self.compose.draft.clone().unwrap_or_else(|| DagDraft {
            nodes: vec![DraftNode {
                output_file: None,
                id: "task".into(),
                title: "Composed task".into(),
                prompt: prompt.clone(),
                depends_on: vec![],
                tools: vec![
                    ToolName::ReadFile,
                    ToolName::WriteFile,
                    ToolName::ListDir,
                    ToolName::Search,
                ],
                suggested_cost: SuggestedCost::Free,
            }],
        });
        let selected = |setting: RouteSetting| -> Option<ModelRoute> {
            let id = if self.compose.draft.is_some() {
                setting.get(&self.config)
            } else {
                &self.compose.route
            };
            self.routes
                .iter()
                .find(|r| r.id == id && hsk_sources::routes::valid_model_id(id))
                .map(Route::model_route)
        };
        let profile_route = self.profile_route();
        if profile_route.is_none() && !self.catalog_live() {
            return Err("live route catalog unavailable; F5 to refresh".into());
        }
        let defaults = SpecDefaults {
            judge_route: if self.config.judge_route.is_empty() {
                None
            } else {
                Some(
                    self.routes
                        .iter()
                        .find(|r| r.id == self.config.judge_route)
                        .ok_or("judge route is not in the live catalog")?
                        .model_route(),
                )
            },
            goal: self.compose.intent.clone(),
            workdir: PathBuf::from(&self.compose.workdir),
            policy: crate::composer::worker_policy(),
            route_for_free: profile_route
                .clone()
                .or_else(|| selected(RouteSetting::Free)),
            route_for_local: profile_route
                .clone()
                .or_else(|| selected(RouteSetting::Local)),
            route_for_paid: profile_route.or_else(|| selected(RouteSetting::Paid)),
            limits: self.config.limits.clone(),
        };
        Ok(SpecRequest {
            draft,
            defaults,
            context: self.context(),
        })
    }
    /// True while the current notice reports a fallback and is drawn in the "needs you" colour.
    pub(crate) fn notice_is_attention(&self) -> bool {
        !self.notice.is_empty() && self.notice_attention.as_ref() == Some(&self.notice)
    }
    /// Exact fallback catalog entries for a planning action on `route`, or the refusal.
    fn fallback_chain(&self, route: &Route) -> Result<Vec<Route>, String> {
        let ids = crate::composer::fallback_ids(&self.config, &[], &route.id);
        crate::composer::resolve_chain(&self.routes, route, &ids).map_err(|e| e.to_string())
    }
    /// Validate the configured fallback chain whenever a catalog arrives, starting at launch.
    fn check_fallbacks(&mut self) {
        let mut error = None;
        for setting in [RouteSetting::Prompt, RouteSetting::Plan] {
            let id = setting.get(&self.config);
            if let Some(route) = self.routes.iter().find(|r| r.id == id) {
                error = error.or(self.fallback_chain(route).err());
            }
        }
        if error != self.fallback_error {
            if let Some(text) = &error {
                self.notice = text.clone();
            }
            self.fallback_error = error;
        }
    }
    pub(crate) fn catalog_live(&self) -> bool {
        self.freshness
            .get(&Source::Routes)
            .is_some_and(|f| f.error.is_none())
    }
    fn open_route_picker(&mut self, setting: RouteSetting) {
        self.route_setting = Some(setting);
        self.screen = Screen::Catalogs;
        self.catalog = 0;
        self.catalog_selected = 0;
        self.catalog_scroll = 0;
        self.catalog_query.clear();
        self.filter_routes();
        if let Some(i) = self
            .route_indices
            .iter()
            .position(|&i| self.routes[i].id == setting.get(&self.config))
        {
            self.catalog_selected = i;
        }
        self.editing = false;
        self.notice = format!("Choose an exact live ID for {}", setting.name());
    }
    fn profile_destination(&self, profile: &str) -> (String, String) {
        use hsk_hermes::profile::ModelConfig;
        match self
            .profile_details
            .get(profile)
            .and_then(|r| r.as_ref().ok())
            .and_then(|c| c.model.as_ref())
        {
            Some(ModelConfig::Name(model)) => ("profile-configured".into(), model.clone()),
            Some(ModelConfig::Settings(s)) => (
                s.provider
                    .clone()
                    .unwrap_or_else(|| "profile-configured".into()),
                s.default
                    .clone()
                    .unwrap_or_else(|| "profile-configured".into()),
            ),
            None => ("profile-configured".into(), "profile-configured".into()),
        }
    }
    pub(crate) fn profile_route(&self) -> Option<ModelRoute> {
        if let Target::Hermes { profile, .. } = &self.compose.target
            && self.compose.provider.is_empty()
        {
            Some(ModelRoute {
                base_url: "http://profile.invalid/v1".into(),
                model: self.profile_destination(profile).1,
                api_key_env: None,
            })
        } else {
            None
        }
    }
    fn needed_route(&self) -> Option<RouteSetting> {
        if self.route_errors.contains_key(&RouteSetting::Judge) {
            return Some(RouteSetting::Judge);
        }
        if self.profile_route().is_some() {
            return None;
        }
        let available = |id: &str| {
            self.routes
                .iter()
                .any(|r| r.id == id && hsk_sources::routes::valid_model_id(id))
        };
        if let Some(draft) = &self.compose.draft {
            draft
                .nodes
                .iter()
                .map(Self::node_setting)
                .find(|s| !available(s.get(&self.config)))
        } else {
            (!available(&self.compose.route)).then_some(RouteSetting::Leaf)
        }
    }
    pub(crate) fn fleet_age_visible(&self, item: &FleetItem) -> bool {
        let limited = match item.source {
            SourceKind::Codex | SourceKind::OmhDag => true,
            SourceKind::HskRun => matches!(
                item.state,
                ItemState::Done | ItemState::Failed | ItemState::Cancelled
            ),
            SourceKind::HskTask => {
                let parent = item.parent.as_ref().and_then(|key| self.parents.get(key));
                parent.is_some_and(|p| {
                    matches!(
                        p.0,
                        ItemState::Done | ItemState::Failed | ItemState::Cancelled
                    )
                })
            }
            _ => false,
        };
        let updated = if item.source == SourceKind::HskTask {
            item.parent
                .as_ref()
                .and_then(|key| self.parents.get(key))
                .map_or(item.updated_ms, |p| p.1)
        } else {
            item.updated_ms
        };
        !limited
            || updated == 0
            || self.now.saturating_sub(updated)
                <= self.config.sources.max_age_days.saturating_mul(86_400_000)
    }
    pub(crate) fn needs_attention(&self, item: &FleetItem) -> bool {
        item.updated_ms > 0
            && self.now.saturating_sub(item.updated_ms)
                <= self
                    .config
                    .sources
                    .attention_window_hours
                    .saturating_mul(3_600_000)
            && (item.attention.is_some()
                || matches!(item.state, ItemState::NeedsYou | ItemState::Failed))
    }
    pub(crate) fn group_name(&self, item: &FleetItem) -> &'static str {
        crate::needs::group(item, &self.attention, self.now)
    }
    pub(crate) fn source_filter(&self) -> &'static str {
        match self.group {
            Some(Source::Runs) => "hk",
            Some(Source::Tmux) => "tm",
            Some(Source::Kanban) => "kb",
            Some(Source::Codex) => "cx",
            Some(Source::Claude) => "cl",
            Some(Source::Hermes) => "he",
            Some(Source::Omp) => "op",
            Some(Source::Dags) => "dg",
            Some(Source::Cron) => "cr",
            Some(Source::LocalAi) => "ai",
            _ => "all",
        }
    }

    pub(crate) fn invalidate_preview(&mut self) {
        self.compose.preview = None;
        self.compose.preview_open = false;
        self.compose.scroll = 0;
        if self
            .compose
            .busy
            .is_some_and(|(_, label)| label == "validating specs")
        {
            self.compose.busy = None;
        }
    }
    fn prepare(&mut self, confirmation: bool) -> Vec<Effect> {
        if let Some(setting) = self.needed_route() {
            self.open_route_picker(setting);
            return vec![];
        }

        let mut target = self.compose.target.clone();
        if let Target::Hermes {
            profile,
            provider,
            model,
        } = &mut target
        {
            if !self.profiles.iter().any(|p| &p.name == profile) {
                self.notice = "Select an available, non-excluded profile".into();
                return vec![];
            }
            if self.compose.provider.is_empty()
                && !self.profile_details.get(profile).is_some_and(|r| r.is_ok())
            {
                self.notice = "Profile configuration unavailable; refresh the profiles catalog before dispatch".into();
                return vec![];
            }
            *provider = (!self.compose.provider.is_empty()).then(|| "custom".into());
            // Specs carry each node's route; a global override would erase DAG route choices.
            *model = None;
        }
        let count = self.compose.hits.iter().filter(|h| h.checked).count();
        let collections = self
            .compose
            .hits
            .iter()
            .filter(|h| h.checked)
            .map(|h| h.collection.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        let purpose = if confirmation {
            PreparePurpose::Confirm {
                target,
                count,
                collections,
            }
        } else {
            PreparePurpose::Preview
        };
        let request = match self.spec_request() {
            Ok(r) => Box::new(r),
            Err(e) => {
                self.notice = e;
                return vec![];
            }
        };
        let id = self.job("validating specs");
        self.compose.preview = None;
        vec![Effect::Prepare {
            id,
            purpose,
            request,
        }]
    }
    fn confirm(&mut self, specs: Vec<TaskSpec>, target: Target, count: usize, collections: String) {
        if let Target::Hermes { profile, .. } = &target
            && !self.profiles.iter().any(|p| &p.name == profile)
        {
            self.notice = "Selected profile is no longer available".into();
            return;
        }
        let judge_routes: BTreeSet<_> = specs
            .iter()
            .flat_map(|s| s.accept.iter())
            .filter_map(|c| {
                if let hsk_types::AcceptCheck::Judge { route, .. } = c {
                    Some(route.model.as_str())
                } else {
                    None
                }
            })
            .collect();
        let routes: BTreeSet<_> = specs
            .iter()
            .map(|s| s.route.model.as_str())
            .chain(judge_routes.iter().copied())
            .collect();
        let count_label = if specs.len() == 1 {
            "1 task".into()
        } else {
            format!("{} tasks", specs.len())
        };
        let destination = match &target {
            Target::Leaf => "Leaf worker".to_owned(),
            Target::Hermes { profile, .. } => format!("Hermes / {profile}"),
        };
        let workdir = specs
            .first()
            .map(|s| s.workdir.display().to_string())
            .unwrap_or_default();
        let mut text = format!("{count_label}   {destination}\nProject   {workdir}\n");
        if matches!(target, Target::Hermes { .. }) {
            text.push_str("HK does not enforce a sandbox for this profile.\n");
        }
        let mut needs_yes = matches!(target, Target::Hermes { .. });
        if let Target::Hermes {
            profile,
            provider: None,
            ..
        } = &target
        {
            let (provider, model) = self.profile_destination(profile);
            text.push_str(&format!(
                "Profile: {profile}\nProvider: {provider}\nModel: {model}\nThe profile's own configuration is used.\n"
            ));
            if count > 0 {
                text.push_str(&format!("{count} snippets from {collections} will be sent to profile {profile}, provider {provider}, model {model}\n"));
            }
        }
        for route in routes {
            if matches!(target, Target::Hermes { provider: None, .. })
                && !judge_routes.contains(route)
            {
                continue;
            }
            let cost = self
                .dispatch_costs
                .get(route)
                .copied()
                .unwrap_or(Cost::Unknown);
            needs_yes |= matches!(
                hsk_sources::routes::request_gate(
                    hsk_sources::routes::RequestAction::Dispatch,
                    route,
                    cost,
                    false,
                    false
                ),
                hsk_sources::routes::Gate::Confirm(_)
            );
            if let Target::Hermes { profile, .. } = &target {
                let url = specs
                    .iter()
                    .find(|s| s.route.model == route)
                    .map(|s| s.route.base_url.as_str())
                    .unwrap_or("");
                text.push_str(&format!(
                    "Profile: {profile}\nProvider: custom ({url})\nModel: {route}\n"
                ));
            }
            text.push_str(&format!(
                "{}{route} [{}]\n",
                if judge_routes.contains(route) {
                    "judge: "
                } else {
                    ""
                },
                badge(cost)
            ));
            if judge_routes.contains(route) {
                text.push_str("Judge receives the task prompt, goal, output files and named input evidence.\n");
            }
            if count > 0 {
                text.push_str(&format!(
                    "{} snippets from {collections} will be sent to {route}\n",
                    count
                ));
            }
        }
        text.push_str(if needs_yes {
            "Type yes then enter to dispatch. Esc cancels."
        } else {
            "Enter to dispatch. Esc cancels."
        });
        self.confirmation = Some(Confirmation {
            text,
            typed: String::new(),
            needs_yes,
            action: ConfirmAction::Dispatch(specs, target),
        });
        self.editing = false;
    }
    fn gate_request(&mut self, mut effect: Effect, typed_yes: bool) -> Vec<Effect> {
        use hsk_sources::routes::{Gate, RequestAction, request_chain_gate};
        let (action, chain, count, inflight) = match &effect {
            Effect::Plan {
                dag,
                route,
                fallbacks,
                context,
                ..
            } => (
                if *dag {
                    RequestAction::Plan
                } else {
                    RequestAction::Prompt
                },
                std::iter::once(route)
                    .chain(fallbacks)
                    .map(|r| (r.id.clone(), r.cost))
                    .collect::<Vec<_>>(),
                context.snippets.len(),
                false,
            ),
            Effect::Probe(route, _) => (
                RequestAction::Probe,
                vec![(route.id.clone(), route.cost)],
                0,
                self.probe_inflight.contains(&route.id),
            ),
            _ => return vec![],
        };
        // The whole chain passes the gate; a remembered approval covers only its own exact ID.
        let entries: Vec<(&str, Cost)> = chain
            .iter()
            .map(|(id, cost)| (id.as_str(), *cost))
            .collect();
        let gated: Vec<&str> = entries
            .iter()
            .filter(|(_, cost)| crate::composer::needs_confirmation(*cost))
            .map(|(id, _)| *id)
            .collect();
        let remembered = &self.paid_approvals;
        let covered =
            |id: &str| typed_yes || (action != RequestAction::Probe && remembered.contains(id));
        let approved = gated.iter().all(|id| covered(id)) && (typed_yes || !gated.is_empty());
        match request_chain_gate(action, &entries, &covered, inflight) {
            Gate::Ignore => vec![],
            Gate::Confirm(mut text) => {
                if count > 0 {
                    text.push_str(&format!(
                        "\n{count} snippets will be sent to {}",
                        chain
                            .iter()
                            .map(|(id, _)| id.as_str())
                            .collect::<Vec<_>>()
                            .join(", then on failure ")
                    ));
                }
                text.push_str("\nType yes then enter. Esc cancels.");
                self.compose.busy = None;
                self.confirmation = Some(Confirmation {
                    text,
                    typed: String::new(),
                    needs_yes: true,
                    action: ConfirmAction::Request(Box::new(effect)),
                });
                vec![]
            }
            Gate::Proceed => {
                if typed_yes && action != RequestAction::Probe {
                    let ids: Vec<String> = if gated.is_empty() {
                        chain.iter().take(1).map(|(id, _)| id.clone()).collect()
                    } else {
                        gated.iter().map(|id| (*id).to_owned()).collect()
                    };
                    self.paid_approvals.extend(ids);
                }
                match &mut effect {
                    Effect::Plan {
                        id,
                        dag,
                        approved: yes,
                        ..
                    } => {
                        *yes = approved;
                        self.compose.busy = Some((
                            *id,
                            if *dag {
                                "planning DAG"
                            } else {
                                "generating prompt"
                            },
                        ));
                    }
                    Effect::Probe(route, yes) => {
                        *yes = approved;
                        self.probe_inflight.insert(route.id.clone());
                    }
                    _ => {}
                }
                vec![effect]
            }
        }
    }
    fn job(&mut self, label: &'static str) -> u64 {
        self.next_job += 1;
        self.compose.busy = Some((self.next_job, label));
        self.notice.clear();
        self.editing = false;
        self.next_job
    }
    pub(crate) fn key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == crossterm::event::KeyEventKind::Release {
            return vec![];
        }
        if key.code == KeyCode::F(2) {
            let index = crate::theme::NAMES
                .iter()
                .position(|n| *n == self.config.theme)
                .unwrap_or(0);
            let names = crate::theme::NAMES;
            self.config.theme = names[(index + 1) % names.len()].into();
            self.theme.palette = crate::theme::Theme::palette(&self.config);
            self.notice = format!("Theme: {}", self.config.theme);
            return vec![];
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.quit = true;
            return vec![Effect::CancelModel];
        }
        if navigation(key.code)
            && let Some(panel) = crate::render::modal_content(self, self.viewport.0)
        {
            let limit = panel.limit(self.viewport.1);
            let page = panel.page_size(self.viewport.1);
            let offset = self.overlay_scroll.min(limit);
            self.overlay_scroll = list_position(key.code, offset, limit + 1, page);
            return vec![];
        }
        if self.source_status {
            if key.code == KeyCode::Char('c') {
                self.paid_approvals.clear();
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('s')) {
                self.source_status = false;
            }
            return vec![];
        }
        if self.help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                self.help = false;
            }
            return vec![];
        }
        if let Some(c) = &mut self.confirmation {
            match key.code {
                KeyCode::Esc => self.confirmation = None,
                KeyCode::Backspace => {
                    c.typed.pop();
                }
                KeyCode::Char(ch) => c.typed.push(ch),
                KeyCode::Enter if !c.needs_yes || c.typed == "yes" => {
                    if let Some(c) = self.confirmation.take() {
                        return match c.action {
                            ConfirmAction::DiscardPrompt => {
                                self.compose.draft = None;
                                self.compose.generated.clear();
                                self.compose.node = 0;
                                self.graph_scroll = 0;
                                self.invalidate_preview();
                                self.focus_field(Field::Intent, false);
                                self.notice = "Using the task intent".into();
                                vec![]
                            }
                            ConfirmAction::Dispatch(specs, target) => {
                                self.job("launching");
                                vec![Effect::Dispatch {
                                    specs,
                                    target,
                                    now: self.now,
                                    yes_paid: c.needs_yes,
                                }]
                            }
                            ConfirmAction::Cancel(dir) => {
                                if self.runs.iter().any(|run| run.dir == dir && run.live()) {
                                    vec![Effect::CancelRun(dir)]
                                } else {
                                    self.notice = "Run is no longer live. No signal sent.".into();
                                    vec![]
                                }
                            }
                            ConfirmAction::Request(effect) => {
                                return self.gate_request(*effect, true);
                            }
                        };
                    }
                }
                _ => {}
            }
            return vec![];
        }
        if self.compose.picker.is_some() {
            self.picker_key(key.code);
            return vec![];
        }
        if key.code == KeyCode::Esc {
            self.notice.clear();
            self.notice_error = false;
            if self.filtering
                || match self.screen {
                    Screen::Fleet => !self.filter.is_empty(),
                    Screen::Catalogs => !self.catalog_query.is_empty(),
                    Screen::Runs => !self.run_query.is_empty(),
                    _ => false,
                }
            {
                self.filtering = false;
                return self.edit_filter(KeyCode::Esc);
            }
            if self.screen == Screen::Fleet && self.run_focus.is_some() {
                self.screen = Screen::Runs;
                return self.leave_run();
            }
            if self
                .compose
                .busy
                .is_some_and(|(_, label)| label == "launching")
            {
                self.notice =
                    "Launch is being recorded; cancel the supervisor from Runs once it starts"
                        .into();
                return vec![];
            }
            if self.compose.busy.is_some() {
                self.compose.busy = None;
                self.notice = "Cancelled pending operation".into();
                return vec![Effect::CancelModel];
            }
            if self.screen == Screen::Catalogs && self.route_setting.is_some() {
                self.screen = Screen::Compose;
            }
            self.focus_field(self.compose.field, false);
            self.filtering = false;
            self.invalidate_preview();
            self.route_setting = None;
            return vec![];
        }
        if self.filtering {
            if key.code == KeyCode::Enter {
                self.filtering = false;
                return vec![];
            }
            return self.edit_filter(if ctrl && key.code == KeyCode::Char('u') {
                KeyCode::Esc
            } else {
                key.code
            });
        }
        if self.screen == Screen::Compose && self.compose.busy.is_none() {
            match key.code {
                KeyCode::F(8)
                    if self.compose.draft.is_some() || !self.compose.generated.is_empty() =>
                {
                    self.editing = false;
                    self.confirmation = Some(Confirmation {
                        text: "Discard the generated plan and prompt edits?\nKeep the task intent, working directory, route and attachments.".into(),
                        typed: String::new(),
                        needs_yes: false,
                        action: ConfirmAction::DiscardPrompt,
                    });
                    return vec![];
                }
                KeyCode::F(6) => {
                    let field = crate::forms::next_section(
                        self.compose.field,
                        key.modifiers.contains(KeyModifiers::SHIFT),
                    );
                    self.focus_field(field, false);
                    return vec![];
                }
                KeyCode::F(7) => {
                    self.editing = false;
                    self.compose.expanded = !self.compose.expanded;
                    return vec![];
                }
                _ => {}
            }
        }
        if ctrl && self.screen == Screen::Compose && self.compose.busy.is_none() {
            if self.editing && !matches!(key.code, KeyCode::Char('r' | 'g' | 'd' | 'p' | 'x' | 'e'))
            {
                self.edit_text(key);
                return vec![];
            }
            match key.code {
                KeyCode::Char('r') => {
                    let id = self.job("retrieving");
                    return vec![Effect::Retrieve {
                        id,
                        query: self.compose.query.clone(),
                        collection: self.compose.collection.clone(),
                    }];
                }
                KeyCode::Char('g' | 'd') => {
                    if self.compose.intent.trim().is_empty() {
                        self.focus_field(Field::Intent, true);
                        self.notice = "Enter an intent first".into();
                        return vec![];
                    }
                    let dag = key.code == KeyCode::Char('d');
                    let setting = if dag {
                        RouteSetting::Plan
                    } else {
                        RouteSetting::Prompt
                    };
                    let Some(route) = self
                        .routes
                        .iter()
                        .find(|r| r.id == setting.get(&self.config))
                        .cloned()
                        .filter(|_| self.catalog_live())
                    else {
                        self.open_route_picker(setting);
                        return vec![];
                    };
                    // No request is prepared while a configured fallback fails catalog validation.
                    let fallbacks = match self.fallback_chain(&route) {
                        Ok(fallbacks) => fallbacks,
                        Err(error) => {
                            self.notice = error.clone();
                            self.fallback_error = Some(error);
                            return vec![];
                        }
                    };
                    let id = self.job(if dag {
                        "planning DAG"
                    } else {
                        "generating prompt"
                    });
                    return self.gate_request(
                        Effect::Plan {
                            id,
                            dag,
                            route,
                            fallbacks,
                            intent: self.compose.intent.clone(),
                            context: self.context(),
                            approved: false,
                        },
                        false,
                    );
                }
                KeyCode::Char('x' | 'p')
                    if self.compose.draft.is_none()
                        && self.compose.intent.trim().is_empty()
                        && self.compose.generated.trim().is_empty() =>
                {
                    self.focus_field(Field::Intent, true);
                    self.notice = "Describe the task or write a prompt first".into();
                }
                KeyCode::Char('x' | 'p') if self.compose.workdir.trim().is_empty() => {
                    self.focus_field(Field::Workdir, true);
                    self.notice = "Enter the project directory".into();
                }
                KeyCode::Char('p') => {
                    let effects = self.prepare(false);
                    self.compose.preview_open = !effects.is_empty();
                    return effects;
                }
                KeyCode::Char('x') => return self.prepare(true),
                KeyCode::Char('e') => {
                    self.focus_field(Field::Prompt, true);
                    self.invalidate_preview();
                }
                _ => {}
            }
            return vec![];
        }
        if self.editing {
            self.edit_text(key);
            return vec![];
        }
        match key.code {
            KeyCode::Char('q') if self.screen != Screen::Compose => {
                self.quit = true;
                return vec![Effect::CancelModel];
            }
            KeyCode::Char('q') => {
                self.notice = "Press Ctrl-C or switch to Fleet (1) to quit".into();
                return vec![];
            }
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('s') => self.source_status = true,
            KeyCode::F(5) => {
                self.notice = "Refreshing sources".into();
                return vec![Effect::Refresh];
            }
            KeyCode::Char('h') if self.screen == Screen::Fleet => {
                self.graph_scroll = self.graph_scroll.saturating_sub(4)
            }
            KeyCode::Char('l') if self.screen == Screen::Fleet => {
                self.graph_scroll = self.graph_scroll.saturating_add(4).min(self.graph_limit())
            }
            KeyCode::Char(tab @ '1'..='5') => {
                self.route_setting = None;
                self.screen = match tab {
                    '1' => Screen::Fleet,
                    '2' => Screen::Compose,
                    '3' => Screen::Catalogs,
                    '4' => Screen::Runs,
                    _ => Screen::NeedsYou,
                };
                return self.leave_run();
            }
            KeyCode::Char('/') if !matches!(self.screen, Screen::Compose | Screen::NeedsYou) => {
                self.filtering = true
            }
            _ => match self.screen {
                Screen::Fleet => match key.code {
                    KeyCode::F(3) => self.fleet_cards = !self.fleet_cards,
                    code if navigation(code) => {
                        let height = self.list_height();
                        let page = usize::from(
                            (height.saturating_sub(2) / self.fleet_row_height(height)).max(1),
                        );
                        self.selected =
                            list_position(code, self.selected, self.visible.len(), page);
                        return self.selected_effect();
                    }
                    KeyCode::Tab if self.run_focus.is_none() => {
                        self.group = match self.group {
                            None => Some(Source::Runs),
                            Some(Source::Runs) => Some(Source::Tmux),
                            Some(Source::Tmux) => Some(Source::Kanban),
                            Some(Source::Kanban) => Some(Source::Codex),
                            Some(Source::Codex) => Some(Source::Claude),
                            Some(Source::Claude) => Some(Source::Hermes),
                            Some(Source::Hermes) => Some(Source::Omp),
                            Some(Source::Omp) => Some(Source::Dags),
                            Some(Source::Dags) => Some(Source::Cron),
                            Some(Source::Cron) => Some(Source::LocalAi),
                            _ => None,
                        };
                        self.refilter();
                        return self.selected_effect();
                    }
                    KeyCode::Enter => return self.open_selected(),
                    KeyCode::Char('a' | 'z' | 'Z' | 'u') => {
                        return self.fleet_attention_key(key.code);
                    }
                    _ => {}
                },
                Screen::Compose
                    if self.compose.busy.is_none()
                        && self.compose.field == Field::Judge
                        && matches!(key.code, KeyCode::Delete | KeyCode::Backspace) =>
                {
                    self.invalidate_preview();
                    return vec![Effect::SaveRoute {
                        setting: RouteSetting::Judge,
                        route: String::new(),
                    }];
                }
                Screen::Compose if self.compose.busy.is_none() => self.compose_key(key.code),
                Screen::Catalogs => match key.code {
                    KeyCode::Char(' ') if self.catalog == 3 && !self.boards_saving => {
                        if let Some(name) = self.filtered_boards().get(self.catalog_selected) {
                            if hsk_sources::kanban::excluded(
                                name,
                                &self.config.sources.exclude_boards,
                            ) || !hsk_sources::kanban::valid_board(name)
                            {
                                self.notice = format!("{name} is excluded");
                                return vec![];
                            }
                            let name = (*name).clone();
                            let mut boards = self.config.sources.boards.clone();
                            if hsk_sources::kanban::excluded(&name, &boards) {
                                boards.retain(|b| {
                                    !hsk_sources::kanban::excluded(b, std::slice::from_ref(&name))
                                });
                            } else {
                                boards.push(name);
                            }
                            self.boards_saving = true;
                            return vec![Effect::SaveBoards(boards)];
                        }
                    }
                    KeyCode::Char('p') if self.catalog == 0 && self.catalog_live() => {
                        if let Some(i) = self.route_indices.get(self.catalog_selected) {
                            return self.gate_request(
                                Effect::Probe(self.routes[*i].clone(), false),
                                false,
                            );
                        }
                    }
                    KeyCode::Tab => {
                        self.catalog = (self.catalog + 1) % 4;
                        self.catalog_selected = 0;
                    }
                    code if navigation(code) => {
                        let page = usize::from(self.list_height().saturating_sub(2).max(1));
                        self.catalog_selected =
                            list_position(code, self.catalog_selected, self.catalog_len(), page);
                    }
                    KeyCode::Enter => match self.catalog {
                        3 => {}
                        0 => {
                            if self.catalog_live()
                                && let Some(i) = self.route_indices.get(self.catalog_selected)
                            {
                                let id = self.routes[*i].id.clone();
                                let setting = self.route_setting.unwrap_or(RouteSetting::Leaf);
                                if !self.config.sources.pinned_routes.contains(&id) {
                                    self.config.sources.pinned_routes.push(id.clone());
                                }
                                self.invalidate_preview();
                                return vec![Effect::SaveRoute { setting, route: id }];
                            }
                            self.notice = "Live catalog unavailable; F5 to refresh".into();
                        }
                        1 => {
                            if let Some(p) = self.filtered_profiles().get(self.catalog_selected) {
                                self.pick_target(Target::Hermes {
                                    profile: p.name.clone(),
                                    provider: None,
                                    model: None,
                                });
                                self.route_setting = None;
                                self.screen = Screen::Compose;
                            }
                        }
                        _ => {
                            if let Some(s) = self.filtered_skills().get(self.catalog_selected) {
                                let name = s.name.clone();
                                self.invalidate_preview();
                                if !self.compose.skills.remove(&name) {
                                    self.compose.skills.insert(name);
                                }
                            }
                        }
                    },
                    _ => {}
                },
                Screen::Runs => match key.code {
                    code if navigation(code) => {
                        let page = crate::run_ui::capacity(self.viewport.1.saturating_sub(6));
                        self.run_selected =
                            list_position(code, self.run_selected, self.run_indices.len(), page);
                    }
                    KeyCode::Enter => {
                        if let Some(row) = self.run_at(self.run_selected) {
                            self.run_focus = Some(RunFocus {
                                key: row.key.clone(),
                                previous_filter: std::mem::take(&mut self.filter),
                                previous_group: self.group.replace(Source::Runs),
                                previous_key: self
                                    .visible
                                    .get(self.selected)
                                    .map(|i| i.key.clone()),
                            });
                            self.screen = Screen::Fleet;
                            self.refilter();
                            self.selected = 0;
                            return self.selected_effect();
                        }
                    }
                    KeyCode::Char('c') => {
                        if let Some(row) = self.run_at(self.run_selected).filter(|r| r.live()) {
                            self.confirmation = Some(Confirmation {
                                text: format!(
                                    "Cancel {}? Enter sends SIGTERM after PID identity check. Esc cancels.",
                                    row.dir.display()
                                ),
                                typed: String::new(),
                                needs_yes: false,
                                action: ConfirmAction::Cancel(row.dir.clone()),
                            });
                        }
                    }
                    _ => {}
                },
                Screen::NeedsYou => return self.needs_screen_key(key.code),
                _ => {}
            },
        }
        vec![]
    }
    fn edit_filter(&mut self, code: KeyCode) -> Vec<Effect> {
        let query = match self.screen {
            Screen::Runs => &mut self.run_query,
            Screen::Catalogs => &mut self.catalog_query,
            Screen::Fleet => &mut self.filter,
            _ => return vec![],
        };
        match code {
            KeyCode::Char(c) => query.push(c),
            KeyCode::Backspace => {
                query.pop();
            }
            KeyCode::Esc => query.clear(),
            _ => return vec![],
        }
        self.filter_changed()
    }
    pub(crate) fn filter_changed(&mut self) -> Vec<Effect> {
        match self.screen {
            Screen::Runs => {
                self.run_scroll = 0;
                // Clearing the query returns to the same run in the unfiltered list.
                self.run_selected = if self.run_query.is_empty() {
                    self.run_indices
                        .get(self.run_selected)
                        .copied()
                        .unwrap_or(0)
                } else {
                    0
                };
                self.filter_runs();
            }
            Screen::Catalogs => {
                self.catalog_scroll = 0;
                self.catalog_selected = 0;
                self.filter_routes();
            }
            Screen::Fleet => {
                self.refilter();
                self.selected = 0;
                return self.selected_effect();
            }
            _ => {}
        }
        vec![]
    }
    fn compose_key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Enter if self.compose.expanded => self.compose.expanded = false,
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus_field(self.compose.field.next(key == KeyCode::BackTab), false);
            }
            KeyCode::Char('h') => self.graph_scroll = self.graph_scroll.saturating_sub(4),
            KeyCode::Char('l') => {
                self.graph_scroll = self.graph_scroll.saturating_add(4).min(self.graph_limit())
            }
            KeyCode::PageDown => self.compose.scroll = self.compose.scroll.saturating_add(10),
            KeyCode::PageUp => self.compose.scroll = self.compose.scroll.saturating_sub(10),
            KeyCode::Up if self.compose.expanded => {
                self.compose.scroll = self.compose.scroll.saturating_sub(1)
            }
            KeyCode::Down if self.compose.expanded => {
                self.compose.scroll = self.compose.scroll.saturating_add(1)
            }
            code if self.compose.field == Field::Models
                && !self.compose.expanded
                && matches!(
                    code,
                    KeyCode::Home | KeyCode::End | KeyCode::Up | KeyCode::Down
                ) =>
            {
                self.compose.cursor = list_position(
                    code,
                    self.compose.cursor,
                    crate::forms::ROLES.len(),
                    crate::forms::ROLES.len(),
                );
            }
            KeyCode::Up => self.compose.cursor = self.compose.cursor.saturating_sub(1),
            KeyCode::Down => {
                let len = match self.compose.field {
                    Field::Skills => self.skills.len(),
                    Field::Snippets => self.compose.hits.len(),
                    _ => 1,
                };
                self.compose.cursor = (self.compose.cursor + 1).min(len.saturating_sub(1));
            }
            KeyCode::Left | KeyCode::Right
                if self.compose.field == Field::Prompt || self.compose.expanded =>
            {
                self.compose.scroll = 0;
                if let Some(d) = &self.compose.draft {
                    self.compose.node = if key == KeyCode::Left {
                        self.compose.node.saturating_sub(1)
                    } else {
                        (self.compose.node + 1).min(d.nodes.len().saturating_sub(1))
                    };
                }
            }
            KeyCode::Enter | KeyCode::Char(' ' | 'i' | 'e')
                if matches!(self.compose.field, Field::Snippets | Field::Skills) =>
            {
                let c = &mut self.compose;
                if c.field == Field::Snippets {
                    let Some(hit) = c.hits.get_mut(c.cursor) else {
                        return;
                    };
                    hit.checked = !hit.checked;
                } else {
                    let Some(skill) = self.skills.get(c.cursor) else {
                        return;
                    };
                    if !c.skills.remove(&skill.name) {
                        c.skills.insert(skill.name.clone());
                    }
                }
                self.invalidate_preview();
            }
            KeyCode::Enter | KeyCode::Char('i' | 'e') => match self.compose.field {
                Field::Models => {
                    if let Some((setting, ..)) = crate::forms::ROLES.get(self.compose.cursor) {
                        self.open_route_picker(*setting);
                    }
                }
                Field::Judge => self.open_route_picker(RouteSetting::Judge),
                Field::Provider if !self.compose.provider.is_empty() => {
                    self.compose.provider.clear();
                    self.invalidate_preview();
                }
                Field::Provider | Field::Route => self.open_route_picker(self.task_setting()),
                Field::Target => self.compose.picker = Some(self.compose.target.clone()),
                _ => {
                    self.focus_field(self.compose.field, true);
                    self.invalidate_preview();
                }
            },
            _ => {}
        }
    }
}
/// Case-insensitive substring test of `needle` (already lowercased) against the concatenated
/// `parts`, lowercasing one character at a time so no joined or lowered copy is allocated.
pub(crate) fn contains_lowercase<const N: usize>(parts: [&str; N], needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    for start in 0..N {
        for (offset, _) in parts[start].char_indices() {
            let mut hay = parts[start][offset..]
                .chars()
                .chain(parts[start + 1..].iter().flat_map(|p| p.chars()))
                .flat_map(char::to_lowercase);
            if needle.chars().all(|n| hay.next() == Some(n)) {
                return true;
            }
        }
    }
    false
}
pub(crate) fn badge(cost: Cost) -> &'static str {
    match cost {
        Cost::Free => "free",
        Cost::Local => "local",
        Cost::Paid => "paid",
        Cost::Unknown => "?",
    }
}
impl App {
    pub(crate) fn stale(&self, source: Source) -> bool {
        self.freshness.get(&source).is_some_and(|f| {
            let interval = match source {
                Source::Runs => self.config.sources.runs_interval_secs,
                Source::Tmux => self.config.sources.tmux_interval_secs,
                Source::Kanban => self.config.sources.kanban_interval_secs,
                Source::Codex => self.config.sources.codex_interval_secs,
                Source::Claude | Source::Hermes | Source::Omp => {
                    self.config.sources.agent_interval_secs
                }
                Source::Dags => self.config.sources.dag_interval_secs,
                Source::Cron => self.config.sources.cron_interval_secs,
                Source::LocalAi => self.config.sources.local_ai_interval_secs,
                _ => return f.error.is_some(),
            };
            f.error.is_some() || self.now.saturating_sub(f.at) > interval.max(1) * 2000
        })
    }
}

pub(crate) fn navigation(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End
    )
}

pub(crate) fn list_position(code: KeyCode, current: usize, len: usize, page: usize) -> usize {
    let last = len.saturating_sub(1);
    match code {
        KeyCode::Home => 0,
        KeyCode::End => last,
        KeyCode::Up => current.saturating_sub(1),
        KeyCode::Down => (current + 1).min(last),
        KeyCode::PageUp => current.saturating_sub(page),
        KeyCode::PageDown => (current + page).min(last),
        _ => current,
    }
}
