//! Opt-in Free Swarm project commands. No daemon, profile changes or implicit reviewer calls.
mod access;
mod admission;
mod brief;
mod gateway;
mod policy;
mod privacy;
mod quality;
mod review;
mod scheduler;
mod store;

pub(crate) use access::Access;
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use hsk_sources::Environment;
use policy::{Plan, capability};
use serde_json::json;
use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
};
use store::Project;
use tokio_util::sync::CancellationToken;

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Create a private-by-default review plan. With no inputs this creates one synthetic example.
    Init {
        dir: PathBuf,
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[command(flatten)]
        brief: brief::Brief,
        /// Add OmniRoute to Basalt. Repeated free model IDs share one allowance.
        #[arg(
            long = "router-model",
            value_name = "ID",
            group = "cloud_route",
            requires = "requests"
        )]
        router_models: Vec<String>,
        /// Use just RattleRoute on loopback. Give the same ID as RR_MODEL, without openrouter/.
        #[arg(
            long,
            value_name = "VENDOR/MODEL:free",
            group = "cloud_route",
            requires = "requests"
        )]
        gateway_model: Option<String>,
        /// Gateway listener port on 127.0.0.1 (default 20138).
        #[arg(long, requires = "gateway_model", value_parser = clap::value_parser!(u16).range(1..))]
        gateway_port: Option<u16>,
        /// Refuse a gateway that does not report a native Rattle checker.
        #[arg(long, requires = "gateway_model")]
        require_rattle: bool,
        /// Keep a local Basalt slot alongside the gateway, including for private files.
        #[arg(long, requires = "gateway_model")]
        with_basalt: bool,
        /// Project request limit for the cloud route. The gateway keeps its own ledger.
        #[arg(long,requires="cloud_route",value_parser=clap::value_parser!(u64).range(1..))]
        requests: Option<u64>,
        /// Duration of the project allowance, starting when the run begins.
        #[arg(long,requires="requests",value_parser=clap::value_parser!(u64).range(1..=31536000))]
        window_secs: Option<u64>,
    },
    /// Start a plan from pool.json and tasks.jsonl. No external routes by default.
    Run {
        plan: PathBuf,
        /// Override tasks.jsonl with an existing task directory or JSONL file.
        #[arg(long)]
        tasks: Option<PathBuf>,
        /// New project directory. Required for execution.
        #[arg(long, required_unless_present = "check")]
        out: Option<PathBuf>,
        /// Preview routes and disclosure. Offline unless --probe is also given.
        #[arg(long)]
        check: bool,
        /// Inspect eligible loopback catalogs and loaded slots without sending prompts.
        #[arg(long, requires = "check")]
        probe: bool,
        /// Permit shareable prompts only if your gateway independently enforces zero spend.
        #[arg(long)]
        allow_cloud: bool,
        /// Allow one fresh, budgeted attempt after a rejected review or exact answer.
        #[arg(long)]
        repair_once: bool,
        /// Stay in the foreground across quota resets and busy periods.
        #[arg(long, conflicts_with = "check")]
        wait: bool,
        #[arg(long)]
        json: bool,
    },
    /// Continue the frozen project, preserving reservations and completed results.
    Resume {
        dir: PathBuf,
        /// Allow replay of read-only work interrupted without a definitive answer.
        #[arg(long)]
        retry_interrupted: bool,
        #[arg(long)]
        wait: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect project progress and remaining project allowances offline.
    Status {
        dir: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Open the live project dashboard. Closing it leaves the driver alone.
    Watch {
        dir: PathBuf,
        #[arg(long)]
        once: bool,
        #[arg(long, default_value = "100x24")]
        size: String,
        #[arg(long)]
        ascii: bool,
        #[arg(long,default_value="neon",value_parser=["ember","tide","paper","neon"])]
        theme: String,
    },
    /// Verify receipts and emit compact JSON for the calling agent or script.
    Review {
        dir: PathBuf,
        /// Inspect one verified worker answer as untrusted JSON.
        #[arg(long)]
        task: Option<String>,
        /// Include the original goal and source snapshots in the single-task view.
        #[arg(long, requires = "task")]
        with_brief: bool,
        /// First exception to include in a summary, starting at zero.
        #[arg(long, default_value_t = 0, conflicts_with = "task")]
        offset: usize,
        /// Maximum number of exceptions to include per summary.
        #[arg(long, default_value_t=25, value_parser=clap::value_parser!(u16).range(1..=100), conflicts_with="task")]
        limit: u16,
    },
    /// Record the parent's explicit decision on reviewed evidence, without calling a model.
    Approve {
        dir: PathBuf,
        #[arg(long)]
        digest: String,
        #[arg(long)]
        reviewer: String,
        /// Resolve each disputed group by choosing a member.
        #[arg(long = "pick", value_name = "GROUP=TASK")]
        picks: Vec<String>,
    },
}

impl Action {
    pub(crate) async fn execute(self, env: &Environment, cancel: CancellationToken) -> Result<u8> {
        match self {
            Self::Init {
                dir,
                project,
                brief,
                router_models,
                gateway_model,
                gateway_port,
                require_rattle,
                with_basalt,
                requests,
                window_secs,
            } => {
                let local = gateway_model.is_none() || with_basalt;
                let cloud = requests.map(|count| {
                    let window = window_secs.unwrap_or(86400);
                    match gateway_model {
                        Some(model) => policy::gateway(
                            model,
                            gateway_port.unwrap_or(20138),
                            require_rattle,
                            count,
                            window,
                        ),
                        None => policy::router(router_models, count, window),
                    }
                });
                policy::init(&dir, &project, &brief, cloud, local)?;
            }
            Self::Run {
                plan,
                tasks,
                out,
                check,
                probe,
                allow_cloud,
                repair_once,
                wait,
                json,
            } => {
                let plan = Plan::load(
                    &tasks.unwrap_or_else(|| plan.join("tasks.jsonl")),
                    &plan.join("pool.json"),
                    allow_cloud,
                    repair_once,
                )?;
                if check {
                    let (code, report) = preview(&plan, json, probe, env, cancel).await?;
                    if let Some(report) = report {
                        println!("{report}");
                    }
                    return Ok(code);
                }
                let dir = out.context("choose a new project with --out DIR")?;
                let project = Project::create(&dir, plan)?;
                return run(project, env, cancel, wait, false, json).await;
            }
            Self::Resume {
                dir,
                wait,
                retry_interrupted,
                json,
            } => {
                return run(
                    Project::open(&dir, true)?,
                    env,
                    cancel,
                    wait,
                    retry_interrupted,
                    json,
                )
                .await;
            }
            Self::Status { dir, json } => return status(&dir, json, false),
            Self::Watch {
                dir,
                once,
                size,
                ascii,
                theme,
            } => {
                let config = hsk_tui::Config {
                    runtime: hsk_tui::RuntimeConfig::from_environment(env),
                    theme,
                    glyphs: if ascii { "ascii" } else { "unicode" }.into(),
                    ..Default::default()
                };
                let mut project = Project::open(&dir, false)?;
                if once || !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
                    let (w, h) = size.split_once('x').context("size must be WIDTHxHEIGHT")?;
                    println!(
                        "{}",
                        hsk_tui::swarm::frame(
                            &project.snapshot().board,
                            &config,
                            (w.parse()?, h.parse()?)
                        )?
                    );
                } else {
                    hsk_tui::swarm::watch(&config, cancel, || {
                        project
                            .follow()
                            .map_err(|e| hsk_tui::Error::Invalid(e.to_string()))?;
                        Ok(project.snapshot().board)
                    })
                    .await?;
                }
            }
            Self::Review {
                dir,
                task,
                with_brief,
                offset,
                limit,
            } => {
                let report = review::collect(
                    &Project::open(&dir, false)?,
                    task.as_deref(),
                    with_brief,
                    offset,
                    usize::from(limit),
                )?;
                println!("{report}");
            }
            Self::Approve {
                dir,
                digest,
                reviewer,
                picks,
            } => review::approve(&dir, digest, reviewer, picks)?,
        }
        Ok(0)
    }
}

async fn preview(
    plan: &Plan,
    json: bool,
    probe: bool,
    env: &Environment,
    cancel: CancellationToken,
) -> Result<(u8, Option<serde_json::Value>)> {
    use policy::Kind;
    let private = plan.private();
    let candidates: Vec<_> = plan
        .tasks
        .iter()
        .map(|t| scheduler::candidates(plan, t, private.contains(&t.id)))
        .collect();
    let mut rows = vec![];
    let mut blocked = 0;
    let mut checks = vec![];
    let mut ready = vec![];
    let at = store::now();
    let mut budgets = vec![];
    let mut max_calls = 0u64;
    let mut max_repairs = 0u64;
    if !json {
        let how = if probe {
            "metadata only"
        } else {
            "offline preview"
        };
        println!(
            "Free Swarm    {how}    $0 spend limit    Tasks {}",
            plan.tasks.len()
        );
    }
    for (k, p) in plan.pool.providers.iter().enumerate() {
        let mut b = store::Budget::new(p, at);
        b.refresh(p, at);
        let allowance = p.quota.as_ref().map_or_else(
            || "local".to_string(),
            |q| {
                format!(
                    "{}/{} requests left per {}s",
                    q.requests - b.used,
                    q.requests,
                    q.window_secs
                )
            },
        );
        budgets.push(b);
        let used = candidates.iter().any(|ids| ids.contains(&k));
        let mut capacity = None;
        let (state, models, serving) = if !used {
            ("unused", vec![], None)
        } else if !probe {
            ("unchecked", vec![], None)
        } else {
            match tokio::select! {
                _=cancel.cancelled()=>return Ok((130, None)),
                x=p.inspect(env,None)=>x
            } {
                Ok(info) => {
                    capacity = info.window.map(|w| w.capacity);
                    (
                        if info.busy { "busy" } else { "ready" },
                        info.models,
                        info.serving,
                    )
                }
                Err(hold) => (hold.note, vec![], None),
            }
        };
        if !json {
            let ids: Vec<_> = p.models.iter().map(|m| m.id.as_str()).collect();
            println!("  {}   {state}   {allowance}   {}", p.name, ids.join(", "));
            if let Some(c) = &capacity {
                println!(
                    "    Gateway    {} ledger requests left    {}/30 minute slots    Rattle {}",
                    c.remaining,
                    c.rate_remaining,
                    if c.rattle { "on" } else { "off" }
                );
            }
            if !models.is_empty() {
                println!("    Verified    {}", models.join(", "));
            }
        }
        checks.push(json!({"provider":p.name,"state":state,"models":models,"serving":serving,"gateway":capacity}));
        ready.push((state, models));
    }
    for (t, ids) in plan.tasks.iter().zip(candidates) {
        let local = private.contains(&t.id);
        let routes: Vec<_> = ids.iter().map(|&k| &plan.pool.providers[k].name).collect();
        let may_send = ids.iter().any(|&k| plan.pool.providers[k].kind.is_cloud());
        let available: Vec<_> = ids
            .iter()
            .filter_map(|&k| {
                let p = &plan.pool.providers[k];
                let (state, models) = &ready[k];
                (*state == "ready"
                    && scheduler::blocked_until(t, p, &budgets[k]) <= at
                    && (p.kind == Kind::Basalt
                        || p.models.iter().any(|m| {
                            models.contains(&m.id)
                                && m.capabilities.iter().any(|c| c == capability(t))
                        })))
                .then_some(&p.name)
            })
            .collect();
        let names = if probe { &available } else { &routes };
        if names.is_empty() {
            blocked += 1;
        }
        max_calls = max_calls.saturating_add(scheduler::turns(t));
        let scope = hsk_types::check_scope(&t.accept);
        let sources = hsk_types::ReviewBrief::from_prompt(&t.prompt)
            .ok()
            .map(|b| b.sources.len());
        let repair = plan.repair_once && policy::repairable(t);
        max_repairs += u64::from(repair);
        let bytes = t.prompt.len() + t.policy.system_prompt.len();
        let context = t.context_from_deps && !t.depends_on.is_empty();
        if !json {
            let names = if names.is_empty() {
                "BLOCKED".to_owned()
            } else {
                names
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            println!(
                "  {}   {}   {}   {scope}{}   {bytes} B{}   {names}",
                t.id,
                capability(t),
                if may_send {
                    "cloud eligible"
                } else {
                    "local only"
                },
                sources.map_or(String::new(), |n| match n {
                    0 => " (goal only)".into(),
                    1 => " (1 source)".into(),
                    _ => format!(" ({n} sources)"),
                }),
                if context { " + evidence" } else { "" }
            );
        }
        rows.push(json!({"id":t.id,"private":local,"capability":capability(t),"eligible":routes,"cloud_eligible":may_send,
            "ready":probe.then_some(available),"prompt_bytes":bytes,"dependencies":t.depends_on,"include_evidence":context,
            "check_scope":scope,"source_count":sources,"repair_once":repair,"max_requests":scheduler::turns(t)}));
    }
    let code = if blocked == 0 { 0 } else { 2 };
    if json {
        let report = json!({"offline":!probe,"spend_limit_usd":0,"cloud_enabled":plan.cloud,
            "repair_once":plan.repair_once,"max_repair_requests":max_repairs,
            "max_requests_first_pass":max_calls,"blocked":blocked,"tasks":rows,"pool":plan.pool,"checks":checks});
        Ok((code, Some(report)))
    } else {
        println!(
            "{blocked} blocked. First pass request limit {max_calls}. Readiness is checked again at dispatch."
        );
        if max_repairs > 0 {
            println!(
                "Additional requests for corrections: up to {max_repairs}, subject to the same limits."
            );
        }
        if rows.iter().any(|r| r["check_scope"] == "evidence") {
            println!(
                "Evidence checks verify cited lines. Review the worker’s conclusion yourself."
            );
        }
        if plan.cloud {
            println!(
                "Shareable tasks may send the system prompt, task text and eligible dependency evidence. The gateway must enforce zero spend."
            );
        }
        Ok((code, None))
    }
}

async fn run(
    mut project: Project,
    env: &Environment,
    cancel: CancellationToken,
    wait: bool,
    retry: bool,
    json: bool,
) -> Result<u8> {
    let dir = project.path.clone();
    if !json {
        eprintln!(
            "Free Swarm    {}    monitor with hk swarm watch {:?}",
            project.plan.run_id, dir
        );
    }
    let code = scheduler::drive(&mut project, env, cancel, wait, retry).await?;
    project.active = false;
    print_status(project, json, false);
    Ok(code)
}

pub(super) fn status(dir: &Path, json: bool, tsv: bool) -> Result<u8> {
    ensure!(!(json && tsv), "choose a single status format");
    print_status(Project::open(dir, false)?, json, tsv);
    Ok(0)
}

fn print_status(project: Project, json: bool, tsv: bool) {
    let view = project.snapshot();
    let id = project.plan.run_id.clone();
    drop(project);
    if json {
        println!("{}", view.json);
    } else if tsv {
        let c = &view.json["counts"];
        println!("RUN\tPHASE\tTOTAL\tDONE\tRUNNING\tQUEUED\tBLOCKED\tREVIEW");
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            id,
            view.board.phase,
            c["total"],
            c["done"],
            c["running"],
            c["queued"],
            c["blocked"],
            c["review"]
        );
    } else {
        let board = view.board;
        println!(
            "Free Swarm    {}    $0 spend limit    {}\n{}",
            board.phase, board.spend, board.counts
        );
        for row in &board.providers {
            println!(
                "  {}   {}   {}   {}",
                row.name, row.status, row.summary, row.details[0]
            );
        }
        let c = &view.json["counts"];
        if c["findings"] != 0 || c["unknown"] != 0 || c["basic"] != 0 {
            println!(
                "{} findings   {} unknown   {} with only basic checks",
                c["findings"], c["unknown"], c["basic"]
            );
        }
        println!("{}", board.hint);
    }
}
