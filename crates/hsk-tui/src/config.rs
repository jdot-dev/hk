use crate::Error;
use hsk_sources::SourcesConfig;
use hsk_types::Limits;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

/// Ambient presentation and home settings captured once at startup.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Home used for default paths.
    pub home: PathBuf,
    /// Disable all terminal colours.
    pub no_color: bool,
    /// Terminal colour capability hint.
    pub colorterm: String,
    /// Terminal type.
    pub term: String,
    /// Whether tmux client switching is available.
    pub in_tmux: bool,
    /// Header host label.
    pub hostname: String,
}
impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            home: ".".into(),
            no_color: false,
            colorterm: String::new(),
            term: String::new(),
            in_tmux: false,
            hostname: "localhost".into(),
        }
    }
}
impl RuntimeConfig {
    /// Derive settings from an explicit environment, without process-global reads.
    pub fn from_environment(env: &hsk_sources::Environment) -> Self {
        Self {
            home: env
                .0
                .get("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| ".".into()),
            no_color: env.0.contains_key("NO_COLOR"),
            colorterm: env.0.get("COLORTERM").cloned().unwrap_or_default(),
            term: env.0.get("TERM").cloned().unwrap_or_default(),
            in_tmux: env.0.contains_key("TMUX"),
            hostname: env
                .0
                .get("HOSTNAME")
                .cloned()
                .unwrap_or_else(|| "localhost".into()),
        }
    }
    /// Default configuration path beneath the captured home.
    pub fn config_path(&self) -> PathBuf {
        self.home.join(".config/hsk/tui.toml")
    }
}

/// Persistent cockpit defaults; secrets are represented only by environment variable names.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Startup settings, omitted from persistent configuration.
    #[serde(skip)]
    pub runtime: RuntimeConfig,
    /// Loaded configuration path, used to persist individual route choices.
    #[serde(skip)]
    pub path: Option<PathBuf>,
    /// Palette name, loaded from the themes directory beside this configuration.
    pub theme: String,
    /// Unicode or ASCII presentation glyphs.
    pub glyphs: String,
    /// Freeze animations and selection fades.
    pub reduce_motion: bool,
    /// Loaded palette TOML by name; populated by load and omitted from saved config.
    #[serde(skip)]
    pub themes: BTreeMap<String, String>,
    /// Sources to refresh; defaults to every fleet and catalog source.
    pub enabled_sources: Vec<String>,
    /// Paths, endpoints, exclusions, and polling intervals.
    pub sources: SourcesConfig,
    /// Optional simple KEY=VALUE files, overlaid into an explicit environment map.
    pub env_files: Vec<PathBuf>,
    /// Route used for prompt generation.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub prompt_route: String,
    /// Route used for DAG planning.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub plan_route: String,
    /// Exact fallback route IDs tried in order after `prompt_route` or `plan_route` fails with a
    /// retryable error. Each is validated against the live catalog and cost-gated like a primary.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plan_fallback_routes: Vec<String>,
    /// Deprecated `HSK_PLAN_FALLBACK_ROUTES` entries, appended to `plan_fallback_routes` and
    /// subject to exactly the same checks; never persisted.
    #[serde(skip)]
    pub env_fallback_routes: Vec<String>,
    /// Initially selected leaf route.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub leaf_route: String,
    /// Optional exact acceptance judge route; empty disables judging.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub judge_route: String,
    /// User-selected exact ID for free DAG suggestions; empty means unset.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub route_for_free: String,
    /// User-selected exact ID for local DAG suggestions; empty means unset.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub route_for_local: String,
    /// User-selected exact ID for paid DAG suggestions; empty means unset.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub route_for_paid: String,
    /// Profiles never offered as targets.
    pub exclude_profiles: Vec<String>,
    /// Editable planning policies.
    pub policy_dir: PathBuf,
    /// Per-task limits.
    pub limits: Limits,
    /// Maximum concurrent workers.
    pub concurrency: usize,
    /// Maximum worker attempts including the first.
    pub max_attempts: u32,
    /// One-shot and non-TTY renders wait at most this long for each source's first snapshot.
    pub once_wait_ms: u64,
    /// Advisory Codex quota thresholds for the guard strip and `hsk quota`.
    pub codex_guard: hsk_sources::quota::CodexGuard,
    /// Acknowledged and snoozed attention items; empty keeps them in memory only.
    #[serde(skip_serializing_if = "path_is_empty")]
    pub attention_state: PathBuf,
}
fn path_is_empty(path: &Path) -> bool {
    path.as_os_str().is_empty()
}
impl Default for Config {
    fn default() -> Self {
        let sources = SourcesConfig {
            tmux_interval_secs: 3,
            kanban_interval_secs: 120,
            dag_interval_secs: 30,
            ..Default::default()
        };
        Self {
            runtime: RuntimeConfig::default(),
            path: None,
            theme: "neon".into(),
            glyphs: "unicode".into(),
            reduce_motion: false,
            themes: BTreeMap::new(),
            enabled_sources: [
                "runs", "tmux", "kanban", "codex", "claude", "hermes", "omp", "dags", "cron",
                "local_ai", "routes", "profiles", "skills", "boards",
            ]
            .map(str::to_owned)
            .to_vec(),
            sources,
            env_files: vec![],
            prompt_route: String::new(),
            plan_route: String::new(),
            plan_fallback_routes: vec![],
            env_fallback_routes: vec![],
            leaf_route: String::new(),
            judge_route: String::new(),
            route_for_free: String::new(),
            route_for_local: String::new(),
            route_for_paid: String::new(),
            exclude_profiles: vec!["legal".into()],
            policy_dir: PathBuf::from(".").join(".config/hsk/policy"),
            limits: Limits::default(),
            concurrency: 4,
            max_attempts: 3,
            once_wait_ms: 5000,
            codex_guard: Default::default(),
            attention_state: PathBuf::new(),
        }
    }
}
impl Config {
    /// Overlay configured files without changing the process environment.
    pub fn environment(
        &self,
        mut base: hsk_sources::Environment,
    ) -> Result<hsk_sources::Environment, Error> {
        let overlay = Environment::load(&self.env_files)?;
        let names: Vec<_> = overlay.0.keys().cloned().collect();
        base.0.extend(overlay.0);
        base.0.insert(
            "HSK_PRIVATE_ENV_KEYS".into(),
            serde_json::to_string(&names)?,
        );
        Ok(base)
    }
    /// Record the deprecated environment fallback chain so that it passes through the same
    /// catalog validation and cost gate as `plan_fallback_routes`.
    pub fn with_environment_fallbacks(mut self, environment: &hsk_sources::Environment) -> Self {
        self.env_fallback_routes = crate::composer::fallback_routes(environment, "");
        self
    }
    /// Load with explicit startup settings; no ambient environment is consulted.
    pub fn load(path: &Path, runtime: RuntimeConfig) -> Result<Self, Error> {
        let env_default = Some(runtime.home.join(".config/environment.d/omniroute.conf"));
        Self::load_with_runtime(path, env_default, runtime)
    }
    pub(crate) fn load_with_env_default(
        path: &Path,
        env_default: Option<PathBuf>,
    ) -> Result<Self, Error> {
        Self::load_with_runtime(path, env_default, RuntimeConfig::default())
    }
    fn load_with_runtime(
        path: &Path,
        env_default: Option<PathBuf>,
        runtime: RuntimeConfig,
    ) -> Result<Self, Error> {
        let defaults = Self {
            sources: SourcesConfig {
                tmux_interval_secs: 3,
                kanban_interval_secs: 120,
                dag_interval_secs: 30,
                ..SourcesConfig::for_home(&runtime.home)
            },
            policy_dir: runtime.home.join(".config/hsk/policy"),
            attention_state: runtime.home.join(".local/state/hsk/attention.json"),
            runtime: runtime.clone(),
            ..Self::default()
        };
        if !path.exists() {
            let mut config = defaults.clone();
            if let Some(env) = env_default.filter(|p| p.is_file()) {
                config.env_files.push(env);
            }
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(mut file) => file.write_all(
                    toml::to_string_pretty(&config)
                        .map_err(|_| Error::Config)?
                        .as_bytes(),
                )?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let mut value = toml::Value::try_from(&defaults).map_err(|_| Error::Config)?;
        let loaded = toml::from_str(&fs::read_to_string(path)?).map_err(|_| Error::Config)?;
        fn overlay(base: &mut toml::Value, extra: toml::Value) {
            if let (Some(base), Some(extra)) = (base.as_table_mut(), extra.as_table()) {
                for (key, value) in extra {
                    if let Some(old) = base.get_mut(key) {
                        overlay(old, value.clone());
                    } else {
                        base.insert(key.clone(), value.clone());
                    }
                }
            } else {
                *base = extra;
            }
        }
        overlay(&mut value, loaded);
        let mut config: Self = value.try_into().map_err(|_| Error::Config)?;
        // Loaded exclusion lists are added to the compiled defaults, never substituted for them.
        config.sources = config.sources.with_default_exclusions();
        if !config.sources.exclusions_replace_defaults {
            hsk_sources::visibility::add_defaults(
                &mut config.exclude_profiles,
                &hsk_sources::visibility::DEFAULT_EXCLUSIONS,
            );
        }
        config.runtime = runtime;
        if config.max_attempts == 0
            || config.concurrency == 0
            || config.limits.max_turns == 0
            || config.limits.wall_clock_secs == 0
        {
            return Err(Error::Config);
        }
        if !crate::theme::NAMES.contains(&config.theme.as_str())
            || !["unicode", "ascii"].contains(&config.glyphs.as_str())
        {
            return Err(Error::Config);
        }
        let palettes = crate::theme::load(&path.parent().unwrap_or(Path::new(".")).join("themes"))?;
        config.themes = crate::theme::NAMES
            .into_iter()
            .zip(palettes)
            .map(|(name, p)| Ok((name.into(), toml::to_string(&p).map_err(|_| Error::Config)?)))
            .collect::<Result<_, Error>>()?;
        config.path = Some(path.to_owned());
        Ok(config)
    }
}

// No Debug or Serialize: environment values never enter App, launch records, or logs.
pub(crate) struct Environment(pub BTreeMap<String, String>);
impl Environment {
    pub(crate) fn load(paths: &[PathBuf]) -> Result<Self, Error> {
        let mut vars = BTreeMap::new();
        for path in paths {
            for line in fs::read_to_string(path)?.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let (key, value) = line.split_once('=').ok_or(Error::Config)?;
                let key = key.trim();
                if key.is_empty()
                    || key.starts_with(|c: char| c.is_ascii_digit())
                    || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    return Err(Error::Config);
                }
                let value = value.trim();
                let value = if value.len() >= 2
                    && ((value.starts_with('"') && value.ends_with('"'))
                        || (value.starts_with('\'') && value.ends_with('\'')))
                {
                    &value[1..value.len() - 1]
                } else {
                    value
                };
                if value.contains('\0') {
                    return Err(Error::Config);
                }
                vars.insert(key.to_owned(), value.to_owned());
            }
        }
        Ok(Self(vars))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RouteSetting {
    Judge,
    Prompt,
    Plan,
    Leaf,
    Free,
    Local,
    Paid,
}
impl RouteSetting {
    pub(crate) const ALL: [Self; 7] = [
        Self::Judge,
        Self::Prompt,
        Self::Plan,
        Self::Leaf,
        Self::Free,
        Self::Local,
        Self::Paid,
    ];
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Judge => "judge_route",
            Self::Prompt => "prompt_route",
            Self::Plan => "plan_route",
            Self::Leaf => "leaf_route",
            Self::Free => "route_for_free",
            Self::Local => "route_for_local",
            Self::Paid => "route_for_paid",
        }
    }
    pub(crate) fn get(self, c: &Config) -> &str {
        match self {
            Self::Judge => &c.judge_route,
            Self::Prompt => &c.prompt_route,
            Self::Plan => &c.plan_route,
            Self::Leaf => &c.leaf_route,
            Self::Free => &c.route_for_free,
            Self::Local => &c.route_for_local,
            Self::Paid => &c.route_for_paid,
        }
    }
    pub(crate) fn set(self, c: &mut Config, id: String) {
        *match self {
            Self::Judge => &mut c.judge_route,
            Self::Prompt => &mut c.prompt_route,
            Self::Plan => &mut c.plan_route,
            Self::Leaf => &mut c.leaf_route,
            Self::Free => &mut c.route_for_free,
            Self::Local => &mut c.route_for_local,
            Self::Paid => &mut c.route_for_paid,
        } = id;
    }
}
/// Persist only one known route setting, retaining comments, unknown keys and all other values.
pub fn save_route(path: &Path, setting: &str, id: &str) -> Result<(), Error> {
    if !RouteSetting::ALL.iter().any(|s| s.name() == setting)
        || !(hsk_sources::routes::valid_model_id(id) || setting == "judge_route" && id.is_empty())
    {
        return Err(Error::Invalid("invalid route setting or model id".into()));
    }
    let mut doc = fs::read_to_string(path)?
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| Error::Config)?;
    let decor = doc
        .get(setting)
        .and_then(toml_edit::Item::as_value)
        .map(|v| v.decor().clone());
    let mut value = toml_edit::value(id);
    if let Some(decor) = decor
        && let Some(v) = value.as_value_mut()
    {
        *v.decor_mut() = decor;
    }
    doc[setting] = value;
    persist_document(path, &doc)
}
/// Persist the explicit board allowlist without changing comments or unrelated settings.
pub(crate) fn save_boards(path: &Path, boards: &[String]) -> Result<(), Error> {
    let mut doc = fs::read_to_string(path)?
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| Error::Config)?;
    let values: toml_edit::Array = boards.iter().map(String::as_str).collect();
    doc["sources"]["boards"] = toml_edit::value(values);
    persist_document(path, &doc)
}
fn persist_document(path: &Path, doc: &toml_edit::DocumentMut) -> Result<(), Error> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.as_file()
        .set_permissions(fs::metadata(path)?.permissions())?;
    file.write_all(doc.to_string().as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| Error::Io(e.error))?;
    Ok(())
}
