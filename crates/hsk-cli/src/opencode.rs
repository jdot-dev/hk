use crate::{RunArgs, runner};
use anyhow::{Context, Result};
use clap::Subcommand;
use hsk_super::{OpenCodeWorker, RunSummary};
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

#[derive(Subcommand)]
pub(crate) enum Action {
    /// List exact opencode/*-free IDs from the native CLI without sending a prompt.
    Models {
        #[arg(long)]
        json: bool,
    },
    /// Send trusted tasks to native OpenCode with read-only tools and file checks.
    #[command(
        after_help = "Use --check before sending project context to an external service. Set a task's route.model to opencode/deepseek-v4.1-flash-free for drafting or opencode/nemotron-3.5-lightning-free for review if listed. Use result_file for outputs. OpenCode is an external process without the leaf file jail."
    )]
    Run {
        #[command(flatten)]
        run: RunArgs,
        /// Override every task's model with one exact ID from 'hk opencode models'.
        #[arg(long)]
        model: Option<String>,
        /// Check models, tools, output paths and dependencies without starting inference.
        #[arg(long)]
        check: bool,
    },
}

impl Action {
    pub(crate) async fn execute(
        self,
        program: PathBuf,
        cancel: CancellationToken,
    ) -> Result<Option<RunSummary>> {
        let mut specs = match &self {
            Self::Models { .. } => vec![],
            Self::Run { run, .. } => runner::load_tasks(&run.tasks)?,
        };
        let private = hsk_tui::dispatch::model_routes(&specs, true)
            .into_iter()
            .filter_map(|r| r.api_key_env)
            .collect();
        let worker = OpenCodeWorker::discover(program, private, &cancel)
            .await
            .context("read native OpenCode models")?;
        match self {
            Self::Models { json } => {
                if json {
                    println!("{}", serde_json::to_string_pretty(worker.models())?);
                } else {
                    for id in worker.models() {
                        println!("{id}");
                    }
                }
            }
            Self::Run { run, model, check } => {
                for spec in &mut specs {
                    if let Some(id) = &model {
                        spec.route.model.clone_from(id);
                    }
                    spec.route.base_url = "opencode://native".into();
                    spec.route.api_key_env = None;
                    spec.validate()?;
                    worker
                        .check(spec)
                        .with_context(|| format!("task {}", spec.id))?;
                }
                if check {
                    run.config().check_plan(&specs)?;
                    for spec in specs {
                        println!("{}\t{}", spec.id, spec.route.model);
                    }
                } else {
                    return Ok(Some(
                        hsk_super::run_all(run.config(), specs, Arc::new(worker), cancel).await,
                    ));
                }
            }
        }
        Ok(None)
    }
}
