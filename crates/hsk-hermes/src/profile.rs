//! Profile discovery and secret-excluding typed YAML views.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use thiserror::Error;

/// A discovered profile and its on-disk location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileEntry {
    /// Directory name, or `default` for the Hermes home.
    pub name: String,
    /// Profile directory containing `config.yaml`.
    pub path: PathBuf,
    /// Why discovery skipped this entry, if applicable.
    pub reason: Option<String>,
}

/// Discovery results, separating missing configs from filesystem failures.
#[derive(Debug, Default)]
pub struct Discovery {
    /// Default profile and usable named profiles, sorted by name then path.
    pub profiles: Vec<ProfileEntry>,
    /// Unusable named profiles, including entries shadowed by the home's default.
    pub skipped: Vec<ProfileEntry>,
    /// Filesystem failures that did not prevent discovery of other entries.
    pub errors: Vec<ProfileError>,
}

/// A per-path load or discovery failure that never retains YAML content.
#[derive(Debug, Error)]
pub enum ProfileError {
    /// A filesystem operation failed.
    #[error("profile I/O error at {path}: {source}")]
    Io {
        /// Path being accessed.
        path: PathBuf,
        /// Operating system error.
        #[source]
        source: io::Error,
    },
    /// YAML syntax or a typed field was invalid; parser details are discarded.
    #[error("invalid profile YAML at {path}")]
    InvalidYaml {
        /// Config file path (no YAML values are included).
        path: PathBuf,
    },
}

/// Discover profiles without parsing configs; always include the default home.
pub fn discover(hermes_home: &Path) -> Discovery {
    let mut result = Discovery {
        profiles: vec![ProfileEntry {
            name: "default".into(),
            path: fs::canonicalize(hermes_home).unwrap_or_else(|_| hermes_home.into()),
            reason: None,
        }],
        ..Discovery::default()
    };
    let profiles_path = hermes_home.join("profiles");
    let entries = match fs::read_dir(&profiles_path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return result,
        Err(source) => {
            result.errors.push(ProfileError::Io {
                path: profiles_path,
                source,
            });
            return result;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(source) => {
                result.errors.push(ProfileError::Io {
                    path: profiles_path.clone(),
                    source,
                });
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let is_link = entry.file_type().is_ok_and(|k| k.is_symlink());
        let mut profile = ProfileEntry {
            name,
            path: fs::canonicalize(&path).unwrap_or_else(|_| path.clone()),
            reason: None,
        };
        match fs::metadata(&path) {
            Ok(kind) if kind.is_dir() => {}
            _ if is_link => {
                profile.reason = Some("symlink does not resolve to a directory".into());
                result.skipped.push(profile);
                continue;
            }
            Ok(_) => continue,
            Err(source) => {
                result.errors.push(ProfileError::Io { path, source });
                continue;
            }
        }
        if profile.name == "default" {
            profile.reason = Some("shadowed by the home's own default profile".into());
            result.skipped.push(profile);
            continue;
        }
        let config_path = profile.path.join("config.yaml");
        match fs::metadata(&config_path) {
            Ok(metadata) if metadata.is_file() => result.profiles.push(profile),
            Ok(_) => {
                profile.reason = Some("config.yaml is not a regular file".into());
                result.skipped.push(profile);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                profile.reason = Some("config.yaml is missing".into());
                result.skipped.push(profile);
            }
            Err(source) => result.errors.push(ProfileError::Io {
                path: config_path,
                source,
            }),
        }
    }
    let sort = |entries: &mut Vec<ProfileEntry>| {
        entries.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    };
    sort(&mut result.profiles);
    sort(&mut result.skipped);
    result
}

/// Parse a config file directly into the allowed subset, discarding unknown keys.
pub fn load(path: &Path) -> Result<ProfileConfig, ProfileError> {
    let file = fs::File::open(path).map_err(|source| ProfileError::Io {
        path: path.into(),
        source,
    })?;
    // Do not retain the parser error: YAML diagnostics can contain secret values.
    let mut options = serde_saphyr::Options::default();
    options.duplicate_keys = serde_saphyr::DuplicateKeyPolicy::LastWins;
    serde_saphyr::from_reader_with_options(file, options)
        .map_err(|_| ProfileError::InvalidYaml { path: path.into() })
}

/// Compare provider names without ASCII case sensitivity (including custom names).
pub fn providers_equal(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// The supported config subset, excluding credential fields at every level.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ProfileConfig {
    /// Primary model, in legacy string or mapping form.
    pub model: Option<ModelConfig>,
    /// Fallback routes, excluding credential keys and credential environment names.
    pub fallback_providers: Option<Vec<FallbackProvider>>,
    /// Enabled toolsets.
    pub toolsets: Option<Vec<String>>,
    /// Agent execution settings.
    pub agent: Option<AgentConfig>,
    /// Context compression settings.
    pub compression: Option<CompressionConfig>,
    /// Memory settings.
    pub memory: Option<MemoryConfig>,
    /// Child delegation settings.
    pub delegation: Option<DelegationConfig>,
    /// Kanban dispatch settings.
    pub kanban: Option<KanbanConfig>,
    /// Maximum simultaneous sessions.
    pub max_live_sessions: Option<i64>,
}

/// Both documented encodings of the primary model setting.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum ModelConfig {
    /// Legacy model name or router alias.
    Name(String),
    /// Structured model settings.
    Settings(ModelSettings),
}

/// Primary model settings without credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ModelSettings {
    /// Default model name or alias.
    pub default: Option<String>,
    /// Provider name.
    pub provider: Option<String>,
    /// API base URL.
    pub base_url: Option<String>,
    /// API mode.
    pub api_mode: Option<String>,
    /// Context window size.
    pub context_length: Option<i64>,
}

/// A fallback model route without credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FallbackProvider {
    /// Provider name.
    pub provider: Option<String>,
    /// Model name.
    pub model: Option<String>,
    /// API base URL.
    pub base_url: Option<String>,
    /// Context window size.
    pub context_length: Option<i64>,
}

/// Agent execution settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct AgentConfig {
    /// Maximum turns.
    pub max_turns: Option<i64>,
    /// Run budget in seconds.
    pub run_budget_seconds: Option<i64>,
    /// Reasoning effort label.
    pub reasoning_effort: Option<String>,
    /// Disabled toolsets.
    pub disabled_toolsets: Option<Vec<String>>,
}

/// Context compression settings.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct CompressionConfig {
    /// Whether compression is enabled.
    pub enabled: Option<bool>,
    /// Fractional compression threshold.
    pub threshold: Option<f64>,
    /// Explicit threshold in tokens, if provided and non-null.
    pub threshold_tokens: Option<i64>,
}

/// Memory provider settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct MemoryConfig {
    /// Memory provider.
    pub provider: Option<String>,
    /// Whether memory is enabled.
    pub memory_enabled: Option<bool>,
}

/// Delegation concurrency, depth and routing settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DelegationConfig {
    /// Child model.
    pub model: Option<String>,
    /// Child provider.
    pub provider: Option<String>,
    /// Maximum concurrent children; no runtime default is inferred.
    pub max_concurrent_children: Option<i64>,
    /// Maximum spawn depth.
    pub max_spawn_depth: Option<i64>,
    /// Maximum one-shot children.
    pub oneshot_max_children: Option<i64>,
    /// Child timeout in seconds, when non-null.
    pub child_timeout_seconds: Option<i64>,
    /// Named child routes.
    pub routes: Option<BTreeMap<String, DelegationRoute>>,
}

/// A named delegation route without credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DelegationRoute {
    /// Model name.
    pub model: Option<String>,
    /// Provider name.
    pub provider: Option<String>,
    /// API base URL.
    pub base_url: Option<String>,
    /// Reasoning effort label.
    pub reasoning_effort: Option<String>,
    /// Route description.
    pub description: Option<String>,
}

/// Kanban dispatch limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct KanbanConfig {
    /// Whether the gateway dispatches work.
    pub dispatch_in_gateway: Option<bool>,
    /// Overall concurrent card limit.
    pub max_in_progress: Option<i64>,
    /// Per-profile concurrent card limit.
    pub max_in_progress_per_profile: Option<i64>,
    /// Failure limit.
    pub failure_limit: Option<i64>,
}
