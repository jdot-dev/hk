use anyhow::{Result, bail};
use std::path::PathBuf;

pub(crate) async fn show(
    path: Option<PathBuf>,
    filter: String,
    json: bool,
    ids: Vec<String>,
    approved: bool,
    all: bool,
) -> Result<u8> {
    let environment = hsk_sources::Environment::capture();
    let startup = hsk_tui::RuntimeConfig::from_environment(&environment);
    let config = hsk_tui::Config::load(&path.unwrap_or_else(|| startup.config_path()), startup)?;
    let environment = config.environment(environment)?;
    if let Some(warning) = hsk_sources::visibility::personal_prefix_warning(&config.sources) {
        eprintln!("hsk: warning: {warning}");
    }
    let http = hsk_sources::RealHttpGet {
        environment: environment.clone(),
    };
    let catalog = tokio::task::spawn_blocking(move || {
        hsk_sources::routes::fetch_catalog(&http, &config.sources, 0)
    })
    .await??;
    if ids.is_empty() {
        let routes: Vec<_> = catalog
            .iter()
            .filter(|r| (all || r.supports_text()) && r.id.contains(&filter))
            .collect();
        if json {
            println!("{}", serde_json::to_string_pretty(&routes)?);
        } else {
            println!("ID\tGROUP\tCONTEXT\tCOST");
            for route in routes {
                println!(
                    "{}\t{}\t{}\t{}",
                    cell(&route.id),
                    cell(&route.group),
                    route
                        .context_length
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".into()),
                    serde_json::to_value(route.cost)?
                        .as_str()
                        .unwrap_or("unknown")
                );
            }
        }
        return Ok(0);
    }
    let mut results = vec![];
    for id in ids {
        results.push(
            match catalog.iter().find(|r| r.id == id && r.supports_text()) {
                Some(route) => hsk_sources::routes::probe(route, &environment, approved).await,
                None => hsk_sources::routes::ProbeResult {
                    id,
                    error: Some("not in the live catalog".into()),
                    latency_ms: 0,
                    served_model: None,
                },
            },
        );
    }
    let failed = results.iter().any(|r| r.error.is_some());
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else {
        for r in results {
            println!("{}\t{}", cell(&r.id), cell(&r.summary()));
        }
    }
    if failed {
        bail!("one or more route probes failed");
    }
    Ok(0)
}
fn cell(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
