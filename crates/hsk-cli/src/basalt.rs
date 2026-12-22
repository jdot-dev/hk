//! Local Basalt discovery and admission. The regular leaf worker owns model I/O and the file jail.
mod endpoint;
mod usage;

use crate::{Mode, RunArgs, runner};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
pub(crate) use endpoint::Endpoint;
use hsk_sources::Environment;
use hsk_super::RunSummary;
use hsk_types::{AcceptCheck, ModelRoute, jail::Jail};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

/// Commands for local Basalt discovery, execution and usage.
#[derive(Args)]
pub(crate) struct Basalt {
    /// Local llama-swap or direct Basalt OpenAI endpoint.
    #[arg(long, global = true, default_value = "http://127.0.0.1:9292/v1")]
    base_url: String,
    /// Name of the local server's bearer key variable, if required.
    #[arg(long, global = true)]
    api_key_env: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// List local Basalt catalog entries without loading a model.
    Models {
        #[arg(long)]
        json: bool,
    },
    /// Show counters for all clients of one loaded model, or read a completed HK run offline.
    Usage {
        /// Read model response events from a Basalt run, including retries.
        #[arg(long, conflicts_with = "model")]
        run: Option<PathBuf>,
        /// Exact loaded model. Defaults to the only loaded Basalt model.
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run jailed local workers on one loaded model, up to its serving slot count.
    Run {
        #[command(flatten)]
        run: RunArgs,
        /// Replace task model IDs with this exact ID or 'auto' for the only loaded model.
        #[arg(long)]
        model: Option<String>,
        /// Wait up to this many seconds for an idle server before the run clock starts.
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(1..))]
        wait_idle: Option<u32>,
        /// Validate tasks and show the effective route and concurrency without inference.
        #[arg(long)]
        check: bool,
    },
}

impl Basalt {
    /// Dispatch a Basalt command through the normal supervisor when running work.
    pub(crate) async fn execute(
        self,
        env: &Environment,
        cancel: CancellationToken,
    ) -> Result<Option<RunSummary>> {
        if let Action::Usage {
            run: Some(path),
            json,
            ..
        } = &self.action
        {
            usage::from_run(path)?.print(*json)?;
            return Ok(None);
        }
        let endpoint = Endpoint::new(&self.base_url, self.api_key_env.as_deref(), env)?;
        let catalog = endpoint.catalog().await?;
        match self.action {
            Action::Models { json } => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&catalog)?);
                } else {
                    println!("MODEL\tSTATE\tCONTEXT\tSOURCE");
                    for m in catalog {
                        println!(
                            "{}\t{}\t{}\t{}",
                            m.id,
                            m.state,
                            m.context_length
                                .map_or_else(|| "?".into(), |n| n.to_string()),
                            m.source
                        );
                    }
                }
            }
            Action::Usage { model, json, .. } => {
                let loaded = endpoint.loaded(&catalog, model.as_deref()).await?;
                loaded.usage(&endpoint).await?.print(json)?;
            }
            Action::Run {
                run,
                model,
                wait_idle,
                check,
            } => {
                let mut specs = runner::load_tasks(&run.tasks)?;
                let mut config = run.config();
                config.check_plan(&specs)?;
                ensure!(!run.out.try_exists()?, "choose a new Basalt run directory");
                let requested = match model.as_deref() {
                    Some(id) => id,
                    None => {
                        let first = &specs[0].route.model;
                        ensure!(
                            specs.iter().all(|s| s.route.model == *first),
                            "Basalt uses one model per run. Set a single task model or pass --model"
                        );
                        first
                    }
                };
                let mut loaded = endpoint.loaded(&catalog, Some(requested)).await?;
                let route = ModelRoute {
                    base_url: endpoint.base_url(),
                    model: loaded.model.clone(),
                    api_key_env: self.api_key_env,
                };
                for spec in &mut specs {
                    spec.route = route.clone();
                    spec.metadata.insert("hk.provider".into(), "basalt".into());
                    if let Some(version) = &loaded.engine {
                        spec.metadata
                            .insert("hk.basalt.engine".into(), version.clone());
                    } else {
                        spec.metadata.remove("hk.basalt.engine");
                    }
                    spec.validate()?;
                    ensure!(
                        !spec
                            .accept
                            .iter()
                            .any(|c| matches!(c, AcceptCheck::Judge { .. })),
                        "task {}: use file checks or a local review task instead of an HTTP judge",
                        spec.id
                    );
                    let jail = Jail::new(&spec.workdir)
                        .with_context(|| format!("task {} workdir", spec.id))?;
                    if let Some(path) = &spec.result_file {
                        jail.write_target(path)
                            .with_context(|| format!("task {} result_file", spec.id))?;
                    }
                }
                if let Some(seconds) = wait_idle
                    && !check
                {
                    loaded = endpoint.wait_idle(loaded, seconds, &cancel).await?;
                }
                // A metrics-disabled server can still serve tasks. Never trust a supplied build ID.
                if !check {
                    let commit = loaded.build_commit(&endpoint).await?;
                    for spec in &mut specs {
                        spec.metadata.remove("hk.basalt.commit");
                        if let Some(id) = &commit {
                            spec.metadata.insert("hk.basalt.commit".into(), id.clone());
                        }
                    }
                }
                config.concurrency = config.concurrency.min(loaded.concurrency.serving);
                let worker = runner::leaf_worker(Mode::Inproc, None, &specs, env)?;
                let admission = format!(
                    "Basalt {}  tasks={}  requested={}  slots={}  concurrency={}  running={}  queued={}",
                    loaded.model,
                    specs.len(),
                    run.concurrency,
                    loaded.concurrency.serving,
                    config.concurrency,
                    loaded.concurrency.running,
                    loaded.concurrency.queued
                );
                if check {
                    println!("{admission}");
                    return Ok(None);
                }
                eprintln!("{admission}");
                let summary = hsk_super::run_all(config, specs, worker, cancel).await;
                if summary.finished && summary.errors.is_empty() {
                    match usage::from_run(&run.out) {
                        Ok(report) => report.print(false)?,
                        Err(error) => eprintln!("Basalt usage unavailable: {error:#}"),
                    }
                }
                return Ok(Some(summary));
            }
        }
        Ok(None)
    }
}
