use anyhow::{Result, bail};
use hsk_sources::{Environment, SourcesConfig};
use std::{fs, io, path::Path};

/// Read public source settings without creating a TUI config, loading auth or applying UI settings.
pub(crate) fn load(environment: &Environment, selected: Option<&Path>) -> Result<SourcesConfig> {
    let runtime = hsk_tui::RuntimeConfig::from_environment(environment);
    let path = runtime.config_path();
    let defaults = SourcesConfig::for_home(&runtime.home);
    let input = match fs::read_to_string(selected.unwrap_or(&path)) {
        Ok(input) => input,
        Err(e) if e.kind() == io::ErrorKind::NotFound && selected.is_none() => return Ok(defaults),
        Err(e) if e.kind() == io::ErrorKind::NotFound => bail!("HSK config missing"),
        Err(_) => bail!("HK source config unavailable"),
    };
    let config = defaults.with_tui_sources(&input)?;
    if let Some(warning) = hsk_sources::visibility::personal_prefix_warning(&config) {
        eprintln!("hsk: warning: {warning}");
    }
    Ok(config)
}
