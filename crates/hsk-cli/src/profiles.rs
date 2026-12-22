use anyhow::{Context, Result};
use hsk_hermes::profile::{self, ModelConfig};
use serde::Serialize;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Serialize)]
struct Row {
    profile: String,
    model: Option<String>,
    provider: Option<String>,
    fallback_chain: Vec<Fallback>,
    max_turns: Option<i64>,
    delegation_children_limit: Option<i64>,
    delegation_routes: usize,
    memory_provider: Option<String>,
}
#[derive(Serialize)]
struct Fallback {
    provider: Option<String>,
    model: Option<String>,
}
#[derive(Serialize)]
struct View {
    profiles: Vec<Row>,
    skipped: Vec<String>,
    skipped_reasons: BTreeMap<String, String>,
    errors: Vec<String>,
}

pub(crate) fn show(
    home: Option<PathBuf>,
    json: bool,
    environment: &hsk_sources::Environment,
) -> Result<u8> {
    let home = match home.or_else(|| environment.0.get("HERMES_HOME").map(PathBuf::from)) {
        Some(home) => home,
        None => PathBuf::from(
            environment
                .0
                .get("HOME")
                .context("HOME is unset; pass --home")?,
        )
        .join(".hermes"),
    };
    let policy = hsk_sources::Visibility::new(&crate::public_sources::load(environment, None)?);
    let mut discovery = profile::discover(&home);
    let allowed = |entry: &profile::ProfileEntry| {
        policy.allows_profile(&entry.name) && !policy.is_private_path(&entry.path)
    };
    discovery.profiles.retain(allowed);
    discovery.skipped.retain(allowed);
    discovery.errors.retain(|e| {
        let path = match e {
            profile::ProfileError::Io { path, .. }
            | profile::ProfileError::InvalidYaml { path } => path,
        };
        !policy.is_private_path(path)
    });
    let mut view = View {
        profiles: vec![],
        skipped_reasons: discovery
            .skipped
            .iter()
            .filter_map(|e| {
                e.reason
                    .as_ref()
                    .map(|reason| (e.name.clone(), reason.clone()))
            })
            .collect(),
        skipped: discovery.skipped.into_iter().map(|e| e.name).collect(),
        errors: discovery
            .errors
            .into_iter()
            .map(|e| e.to_string())
            .collect(),
    };
    for entry in discovery.profiles {
        let path = entry.path.join("config.yaml");
        if path
            .canonicalize()
            .is_ok_and(|actual| policy.is_private_path(&actual))
        {
            continue;
        }
        let config = match profile::load(&path) {
            Ok(config) => config,
            Err(error) => {
                view.errors.push(error.to_string());
                continue;
            }
        };
        let (model, provider) = match config.model {
            Some(ModelConfig::Name(name)) => (Some(name), None),
            Some(ModelConfig::Settings(settings)) => (settings.default, settings.provider),
            None => (None, None),
        };
        view.profiles.push(Row {
            profile: entry.name,
            model,
            provider,
            fallback_chain: config
                .fallback_providers
                .unwrap_or_default()
                .into_iter()
                .map(|f| Fallback {
                    provider: f.provider,
                    model: f.model,
                })
                .collect(),
            max_turns: config.agent.and_then(|a| a.max_turns),
            delegation_children_limit: config
                .delegation
                .as_ref()
                .and_then(|d| d.max_concurrent_children),
            delegation_routes: config
                .delegation
                .and_then(|d| d.routes)
                .map_or(0, |r| r.len()),
            memory_provider: config.memory.and_then(|m| m.provider),
        });
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&view)?);
    } else {
        println!(
            "PROFILE\tMODEL\tPROVIDER\tFALLBACK CHAIN\tMAX_TURNS\tDELEGATION CHILDREN LIMIT\tDELEGATION ROUTES\tMEMORY PROVIDER"
        );
        for row in &view.profiles {
            let fallbacks = row
                .fallback_chain
                .iter()
                .map(|f| {
                    format!(
                        "{}/{}",
                        cell(f.provider.as_deref()),
                        cell(f.model.as_deref())
                    )
                })
                .collect::<Vec<_>>()
                .join(" -> ");
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                cell(Some(&row.profile)),
                cell(row.model.as_deref()),
                cell(row.provider.as_deref()),
                fallbacks,
                row.max_turns.map_or("-".into(), |n| n.to_string()),
                row.delegation_children_limit
                    .map_or("-".into(), |n| n.to_string()),
                row.delegation_routes,
                cell(row.memory_provider.as_deref())
            );
        }
        for skipped in &view.skipped {
            println!(
                "Skipped: {} ({})",
                cell(Some(skipped)),
                cell(view.skipped_reasons.get(skipped).map(String::as_str))
            );
        }
        for error in &view.errors {
            eprintln!("{error}");
        }
    }
    Ok(u8::from(!view.errors.is_empty()))
}

fn cell(value: Option<&str>) -> String {
    value
        .unwrap_or("-")
        .chars()
        .flat_map(char::escape_default)
        .collect()
}
