use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use hsk_sources::{
    Environment, RealCommandRunner, RealHttpGet,
    routes::{self, Route},
};
use hsk_tui::{
    Config, RuntimeConfig,
    composer::{self, PlanResult, SpecDefaults, SpecRequest},
};
use std::{fs, path::PathBuf};

#[derive(Args)]
pub(crate) struct Inputs {
    #[arg(long)]
    yes_paid: bool,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    route: String,
    /// Exact fallback route ID tried, in the order given, when --route fails with a retryable
    /// error; replaces plan_fallback_routes from the config. Validated and cost-gated like --route.
    #[arg(long = "fallback-route", value_name = "ID")]
    fallback_route: Vec<String>,
    #[arg(long)]
    workdir: PathBuf,
    #[arg(long)]
    search: Option<String>,
    #[arg(long, requires = "search")]
    collection: Option<String>,
    #[arg(long, requires = "search", value_parser=clap::value_parser!(u32).range(1..))]
    take: Option<u32>,
    #[arg(long)]
    skill: Vec<String>,
}
#[derive(Subcommand)]
pub(crate) enum Plan {
    /// Generate a worker prompt using the same templates and context as Compose.
    Prompt {
        #[command(flatten)]
        inputs: Inputs,
        /// Describe the task. Optional lines: Decision:, Constraints:, Required sections: Findings, Rollback.
        #[arg(long)]
        intent: String,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Generate and validate a DAG, writing its draft and executable node specs.
    Dag {
        #[command(flatten)]
        inputs: Inputs,
        /// Describe one deliverable or independent reports. Decision:, Constraints: and Required sections: lines guide the final worker.
        #[arg(long)]
        goal: String,
        #[arg(long)]
        leaf_route: String,
        /// Exact acceptance judge route for final DAG nodes.
        #[arg(long)]
        judge_route: Option<String>,
        #[arg(long)]
        route_for_free: Option<String>,
        #[arg(long)]
        route_for_local: Option<String>,
        #[arg(long)]
        route_for_paid: Option<String>,
        #[arg(long)]
        out: PathBuf,
    },
}
#[derive(Args)]
pub(crate) struct Dispatch {
    #[arg(long, default_value_t = 3, value_parser=clap::value_parser!(u32).range(1..))]
    max_attempts: u32,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    tasks: PathBuf,
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..))]
    concurrency: Option<u32>,
    #[arg(long)]
    yes_paid: bool,
}
fn load(path: Option<PathBuf>) -> Result<(Config, Environment)> {
    let environment = Environment::capture();
    let runtime = RuntimeConfig::from_environment(&environment);
    let config = Config::load(&path.unwrap_or_else(|| runtime.config_path()), runtime)?;
    let environment = config.environment(environment)?;
    let config = config.with_environment_fallbacks(&environment);
    if let Some(warning) = hsk_sources::visibility::personal_prefix_warning(&config.sources) {
        eprintln!("hsk: warning: {warning}");
    }
    Ok((config, environment))
}
fn exact<'a>(catalog: &'a [Route], id: &str) -> Result<&'a Route> {
    catalog
        .iter()
        .find(|r| r.id == id && r.supports_text())
        .with_context(|| format!("route {id:?} is not in the live catalog"))
}
fn show_checks(label: &str, checks: &[hsk_types::AcceptCheck]) {
    let kinds = checks
        .iter()
        .map(hsk_types::AcceptCheck::kind)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    let scope = hsk_types::check_scope(checks);
    if kinds.is_empty() {
        eprintln!("{label} checks: {scope}");
    } else {
        eprintln!("{label} checks: {scope} ({kinds})");
    }
}
impl Plan {
    pub(crate) async fn run(self) -> Result<u8> {
        let (inputs, intent, dag, output, mappings) = match self {
            Self::Prompt {
                inputs,
                intent,
                out,
            } => (inputs, intent, false, out, None),
            Self::Dag {
                inputs,
                goal,
                leaf_route,
                judge_route,
                route_for_free,
                route_for_local,
                route_for_paid,
                out,
            } => (
                inputs,
                goal,
                true,
                Some(out),
                Some((
                    leaf_route,
                    route_for_free,
                    route_for_local,
                    route_for_paid,
                    judge_route,
                )),
            ),
        };
        let approved = inputs.yes_paid;
        let (mut config, environment) = load(inputs.config)?;
        if let Some(take) = inputs.take {
            config.sources.retrieval_limit = take as usize;
        }
        let original_goal = intent.clone();
        let c = config.clone();
        let env = environment.clone();
        let (chain, context, defaults) = tokio::task::spawn_blocking(move || -> Result<_> {
            let catalog = routes::fetch_catalog(&RealHttpGet { environment: env }, &c.sources, 0)?;
            let route = exact(&catalog, &inputs.route)?.clone();
            // Fallbacks are exact catalog entries and pass the same cost gate as the primary,
            // whether they come from flags, the config or the deprecated environment variable.
            let ids = composer::fallback_ids(&c, &inputs.fallback_route, &route.id);
            let fallbacks = composer::resolve_chain(&catalog, &route, &ids)?;
            let workdir = inputs
                .workdir
                .canonicalize()
                .context("working directory must exist")?;
            anyhow::ensure!(workdir.is_dir(), "working directory must be a directory");
            let defaults = if let Some((leaf, free, local, paid, judge)) = mappings {
                exact(&catalog, &leaf)?;
                let judge_route = judge
                    .map(|id| -> Result<_> {
                        let route = exact(&catalog, &id)?;
                        if composer::needs_confirmation(route.cost) && !approved {
                            bail!("judge route {id:?} requires --yes-paid");
                        }
                        Ok(route.model_route())
                    })
                    .transpose()?;
                Some(SpecDefaults {
                    judge_route,
                    goal: original_goal,
                    workdir: workdir.clone(),
                    policy: composer::worker_policy(),
                    limits: c.limits.clone(),
                    route_for_free: Some(
                        exact(&catalog, free.as_deref().unwrap_or(&leaf))?.model_route(),
                    ),
                    route_for_local: Some(
                        exact(&catalog, local.as_deref().unwrap_or(&leaf))?.model_route(),
                    ),
                    route_for_paid: Some(
                        exact(&catalog, paid.as_deref().unwrap_or(&leaf))?.model_route(),
                    ),
                })
            } else {
                None
            };
            // Refuse an unapproved paid or unknown-cost chain entry before retrieval or any request.
            if let routes::Gate::Confirm(refusal) =
                composer::chain_gate(dag, &route, &fallbacks, &|_| approved)
            {
                bail!(refusal);
            }
            let snippets = if let Some(query) = inputs.search {
                let found = hsk_sources::retrieval::RetrievalReader::default().search(
                    &RealCommandRunner,
                    &c.sources,
                    &query,
                    inputs.collection.as_deref(),
                    0,
                );
                if let Some(error) = found.error {
                    bail!("retrieval: {error}");
                }
                found.items
            } else {
                vec![]
            };
            let mut selected = vec![];
            if !inputs.skill.is_empty() {
                let skills = hsk_sources::skills::SkillsReader::default().refresh(&c.sources, 0);
                if let Some(error) = skills.error {
                    bail!("skills: {error}");
                }
                for name in inputs.skill {
                    let skill = skills
                        .items
                        .iter()
                        .find(|s| s.name == name)
                        .with_context(|| format!("skill {name:?} is not in the catalog"))?;
                    if !selected.contains(skill) {
                        selected.push(skill.clone());
                    }
                }
            }
            Ok((
                (route, fallbacks),
                composer::context(workdir, &snippets, &selected),
                defaults,
            ))
        })
        .await??;
        // Validate the whole chain again against a fresh catalog immediately before the request.
        let (c, env) = (config.clone(), environment.clone());
        let (route, fallbacks) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut chain: Vec<Route> = std::iter::once(chain.0).chain(chain.1).collect();
            let checks: Vec<_> = chain.iter().map(Route::model_route).collect();
            let http = RealHttpGet { environment: env };
            let costs = routes::validate_fresh(&http, &c.sources, &checks, 0)?;
            for (entry, cost) in chain.iter_mut().zip(costs) {
                entry.cost = cost;
            }
            let route = chain.remove(0);
            Ok((route, chain))
        })
        .await??;
        let colours = config.clone();
        let planned = composer::plan(
            config,
            environment,
            composer::PlanRequest {
                dag,
                route,
                fallbacks,
                intent,
                context: context.clone(),
                approved,
                deadline: None,
            },
        )
        .await?;
        let record = planned.route;
        eprintln!(
            "Route: requested {}; chain {}; served by {}{}",
            record.requested,
            record.chain.join(" -> "),
            record.served_by,
            record
                .served_model
                .as_ref()
                .map(|model| format!(" (model {model})"))
                .unwrap_or_default()
        );
        if let Some(notice) = record.fallback_notice() {
            use std::io::IsTerminal;
            if std::io::stderr().is_terminal() {
                eprintln!("{}", composer::attention_text(&colours, &notice));
            } else {
                eprintln!("{notice}");
            }
        }
        match planned.result {
            PlanResult::Prompt(prompt) => {
                show_checks("Prompt", &prompt.accept);
                if let Some(path) = output {
                    fs::write(path, &prompt.prompt)?;
                } else {
                    println!("{}", prompt.prompt);
                }
                eprintln!(
                    "Snippet docids: {}",
                    if prompt.snippet_docids.is_empty() {
                        "(none)".into()
                    } else {
                        prompt.snippet_docids.join(", ")
                    }
                );
            }
            PlanResult::Dag(draft) => {
                let specs = SpecRequest {
                    draft: draft.clone(),
                    defaults: defaults.context("DAG defaults missing")?,
                    context,
                }
                .build()?;
                let dir = output.context("DAG output directory missing")?;
                // Avoid dispatching old specs accidentally on a repeated export.
                anyhow::ensure!(
                    !dir.exists() || fs::read_dir(&dir)?.next().is_none(),
                    "DAG output directory must be empty: {}",
                    dir.display()
                );
                fs::create_dir_all(&dir)?;
                for spec in specs {
                    show_checks(&spec.id, &spec.accept);
                    let name = format!("{}.task.json", spec.id);
                    fs::write(dir.join(name), serde_json::to_vec_pretty(&spec)?)?;
                }
                fs::write(dir.join("dag.json"), serde_json::to_vec_pretty(&draft)?)?;
                // Not `.json`: every JSON file in a plan directory is read as a task spec.
                fs::write(
                    dir.join("route.record"),
                    serde_json::to_vec_pretty(&record)?,
                )?;
                println!("{}", composer::graph_text(&draft)?);
            }
        }
        Ok(0)
    }
}
impl Dispatch {
    pub(crate) async fn run(self) -> Result<u8> {
        let (config, environment) = load(self.config)?;
        let launch = tokio::task::spawn_blocking(move || -> Result<_> {
            let specs = crate::runner::load_tasks(&self.tasks)?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis()
                .min(u64::MAX as u128) as u64;
            Ok(hsk_tui::dispatch::dispatch_with_attempts(
                &std::env::current_exe()?,
                &config.sources.runs_root,
                &specs,
                &hsk_tui::dispatch::Target::Leaf,
                self.concurrency
                    .map(|n| n as usize)
                    .unwrap_or(config.concurrency),
                now,
                &hsk_tui::dispatch::DetachedLauncher {
                    environment: environment.clone(),
                },
                &RealHttpGet { environment },
                &config.sources,
                self.yes_paid,
                self.max_attempts,
            )?)
        })
        .await??;
        println!("{}", launch.run_dir.display());
        Ok(0)
    }
}
