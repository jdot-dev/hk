#![forbid(unsafe_code)]

mod basalt;
mod bench;
mod brief;
mod compose;
mod deck;
mod opencode;
mod profiles;
mod public_sources;
mod quota;
mod routes;
mod runner;
mod swarm;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use hsk_super::{RunConfig, RunSummary};
use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(
    name = "hk",
    version,
    about = "Supervise policy-driven workers and measure their cost"
)]
struct Cli {
    /// Internal detached-session bootstrap used by the TUI.
    #[arg(long, hide = true, global = true)]
    detach: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print a read-only Markdown report of HK task evidence from the last 24 hours.
    Brief(brief::Brief),
    /// Print the Codex quota from recent rollouts; exits 2 at or above the stop threshold.
    Quota(quota::Quota),
    /// Open the J-Deck Agent view for a run.
    Deck(deck::Deck),
    /// Generate prompts or DAG specs without opening the cockpit.
    Plan {
        #[command(subcommand)]
        command: compose::Plan,
    },
    /// Validate, confirm and start a detached native leaf run.
    Dispatch(compose::Dispatch),
    /// Enumerate or probe HTTP model IDs. For native OpenCode use 'hk opencode models'.
    Routes {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, default_value = "")]
        filter: String,
        #[arg(long)]
        json: bool,
        #[arg(long, num_args=1..)]
        probe: Vec<String>,
        #[arg(long)]
        yes_paid: bool,
    },
    /// Open the fleet cockpit, or print a snapshot without a terminal.
    Tui {
        /// Use an alternate cockpit configuration.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Print a single text frame. This is automatic when output is piped.
        #[arg(long)]
        once: bool,
        /// Write a standalone HTML frame and exit.
        #[arg(long)]
        snapshot_html: Option<PathBuf>,
        /// Open this tab. Dense, acceptance and dag9 fixtures are available in demo mode.
        #[arg(long, default_value = "fleet", value_parser = ["fleet", "fleet-dense", "fleet-acceptance", "compose", "compose-dag9", "catalogs", "catalogs-routes", "catalogs-profiles", "catalogs-skills", "catalogs-boards", "runs", "needs-you"])]
        screen: String,
        /// Text or HTML frame dimensions. Live sessions follow the terminal size.
        #[arg(long, default_value = "120x36", value_name = "WIDTHxHEIGHT")]
        size: String,
        #[arg(long, value_parser = ["ember", "tide", "paper", "neon"])]
        theme: Option<String>,
        /// Show one synthetic frame with no live sources, model calls or dispatch.
        #[arg(long)]
        demo: bool,
        /// Use plain ASCII glyphs.
        #[arg(long)]
        ascii: bool,
    },
    /// Run task specifications with native leaf workers.
    Run {
        #[command(flatten)]
        run: RunArgs,
        #[arg(long, value_enum, default_value_t = Mode::Inproc)]
        mode: Mode,
        #[arg(long)]
        leaf_bin: Option<PathBuf>,
    },
    /// Discover local Basalt models, inspect usage or run a slot-limited swarm.
    Basalt(basalt::Basalt),
    /// Offer one swarm plan or run to a trusted MCP client over stdio.
    Mcp(swarm::Access),
    /// Serve one swarm plan or run as authenticated loopback HTTP using HK_CLIENT_KEY.
    Serve {
        #[command(flatten)]
        access: swarm::Access,
        /// Bind 127.0.0.1 on this port. Use zero for an OS-assigned port.
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    /// Schedule a private-by-default, quota-aware Free Swarm and collect its results.
    #[command(visible_alias = "free-swarm")]
    Swarm {
        #[command(subcommand)]
        action: swarm::Action,
    },
    /// List free native OpenCode models or supervise a foreground swarm.
    #[command(name = "opencode")]
    OpenCode {
        #[command(subcommand)]
        action: opencode::Action,
        /// Native OpenCode executable.
        #[arg(long, global = true, default_value = "opencode")]
        opencode_bin: PathBuf,
    },
    /// Run tasks through Hermes with launch-local profile/model selection.
    #[command(
        after_help = "Hermes and other external workers do not watch stdin. If HK is killed with SIGKILL, its Hermes children keep running. Run such fleets inside tmux or a systemd scope and stop the scope."
    )]
    Hermes {
        #[command(flatten)]
        run: RunArgs,
        #[arg(long)]
        profile: String,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, requires = "provider")]
        base_url: Option<String>,
        #[arg(long, default_value = "hermes")]
        hermes_bin: PathBuf,
    },
    /// Summarize an existing run, including one still in progress.
    Status {
        dir: PathBuf,
        /// Include the complete machine-readable run summary.
        #[arg(long, conflicts_with_all = ["pretty", "tsv"])]
        json: bool,
        /// Show the terminal summary even when piped.
        #[arg(long, conflicts_with = "tsv")]
        pretty: bool,
        /// Print tab-separated counters. This is the default when piped.
        #[arg(long)]
        tsv: bool,
    },
    /// Print an allowlisted view of Hermes profiles.
    Profiles {
        #[arg(long)]
        home: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Benchmark against a separately launched loopback mock process.
    Bench(bench::BenchArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Inproc,
    Subprocess,
}

#[derive(Args)]
struct RunArgs {
    #[arg(long)]
    tasks: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    concurrency: u32,
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    max_attempts: u32,
    #[arg(long)]
    deadline: Option<u64>,
    #[arg(long)]
    run_id: Option<String>,
}

impl RunArgs {
    fn config(&self) -> RunConfig {
        RunConfig {
            run_id: self.run_id.clone().unwrap_or_else(run_id),
            out_dir: self.out.clone(),
            concurrency: self.concurrency as usize,
            max_attempts: self.max_attempts,
            run_deadline_secs: self.deadline,
        }
    }
}

fn run_id() -> String {
    format!("{}-{}", hsk_types::now_rfc3339(), std::process::id())
}

fn sibling(name: &str) -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("executable has no parent")?
        .join(name))
}

// Explicit relative executable paths must survive the worker's change of directory.
fn executable(path: &Path) -> Result<PathBuf> {
    if path.is_relative() && path.components().count() > 1 {
        Ok(std::env::current_dir()?.join(path))
    } else {
        Ok(path.to_path_buf())
    }
}

fn succeeded(summary: &RunSummary) -> bool {
    summary.finished
        && summary.errors.is_empty()
        && summary.done == summary.tasks
        && summary.not_accepted == 0
        && summary.inconclusive == 0
}

fn terminal_summary(s: &RunSummary) -> String {
    let state = if !s.errors.is_empty() {
        "read errors"
    } else if !s.finished {
        "incomplete"
    } else if s.done != s.tasks {
        "finished with issues"
    } else if s.not_accepted > 0 || s.inconclusive > 0 {
        "review needed"
    } else {
        "finished"
    };
    let safe = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
    let duration = |ms: u64| {
        if ms < 1000 {
            format!("{ms}ms")
        } else {
            format!("{}.{:03}s", ms / 1000, ms % 1000)
        }
    };
    let mut lines = vec![
        format!("Run  {}  [{state}]", safe(&s.run_id)),
        format!(
            "Tasks   {}/{} complete   {} done   {} blocked",
            s.completed, s.tasks, s.done, s.blocked
        ),
    ];
    for (n, label) in [
        (s.failed, "failed"),
        (s.cancelled, "cancelled"),
        (s.timed_out, "timed out"),
        (s.budget_exceeded, "over budget"),
        (s.max_turns, "hit the turn limit"),
        (s.model_warnings, "model warnings"),
    ] {
        if n > 0 {
            lines.push(format!("        {n} {label}"));
        }
    }
    if s.accepted > 0 || s.not_accepted > 0 || s.inconclusive > 0 {
        lines.push(format!(
            "Checks  {} accepted   {} rejected   {} inconclusive",
            s.accepted, s.not_accepted, s.inconclusive
        ));
    }
    let mut time = format!("Time    {} elapsed", duration(s.wall_ms));
    if s.completed > 0 {
        time.push_str(&format!(
            "   p50 {}   p95 {}",
            duration(s.p50_wall_ms),
            duration(s.p95_wall_ms)
        ));
    }
    lines.push(time);
    let mut cooldowns: Vec<_> = s.cooldowns.iter().collect();
    cooldowns.sort_by_key(|(id, _)| *id);
    for (id, reason) in cooldowns {
        lines.push(format!("Wait    {}  {}", safe(id), safe(reason)));
    }
    lines.join("\n")
}

fn print_summary(summary: &RunSummary, json: bool, pretty: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(summary)?);
        return Ok(());
    }
    if pretty {
        println!("{}", terminal_summary(summary));
    } else {
        println!(
            "RUN\tTASKS\tCOMPLETED\tBLOCKED\tDONE\tACCEPTED\tNOT_ACCEPTED\tINCONCLUSIVE\tFAILED\tCANCELLED\tTIMED_OUT\tBUDGET_EXCEEDED\tMAX_TURNS\tWALL_MS\tP50_MS\tP95_MS\tFINISHED"
        );
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            summary.run_id,
            summary.tasks,
            summary.completed,
            summary.blocked,
            summary.done,
            summary.accepted,
            summary.not_accepted,
            summary.inconclusive,
            summary.failed,
            summary.cancelled,
            summary.timed_out,
            summary.budget_exceeded,
            summary.max_turns,
            summary.wall_ms,
            summary.p50_wall_ms,
            summary.p95_wall_ms,
            summary.finished
        );
        for (id, reason) in &summary.cooldowns {
            println!("{id}\tBLOCKED\t{reason}");
        }
    }
    for error in &summary.errors {
        eprintln!("{error}");
    }
    Ok(())
}

/// Run the swarm CLI with the current command line and process environment.
pub fn run_cli() -> std::process::ExitCode {
    run(Cli::parse())
}

/// Open the HK cockpit on an interactive terminal when no command was supplied.
pub fn run_hk() -> std::process::ExitCode {
    if std::env::args_os().len() == 1 {
        let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let default = if interactive { "tui" } else { "--help" };
        return run(Cli::parse_from(["hk", default]));
    }
    run_cli()
}

fn run(cli: Cli) -> std::process::ExitCode {
    if cli.detach
        && let Err(error) = nix::unistd::setsid()
    {
        eprintln!("hsk: detached session: {error}");
        return std::process::ExitCode::FAILURE;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("hsk: runtime: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(execute(cli)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("hsk: {error:#}");
            1
        }
    };
    std::process::ExitCode::from(code)
}

async fn execute(cli: Cli) -> Result<u8> {
    match cli.command {
        Command::Deck(args) => return args.open(),
        Command::Brief(args) => return args.run(),
        Command::Quota(args) => return args.run(),
        Command::Plan { command } => return command.run().await,
        Command::Dispatch(args) => return args.run().await,
        Command::Routes {
            all,
            config,
            filter,
            json,
            probe,
            yes_paid,
        } => return routes::show(config, filter, json, probe, yes_paid, all).await,
        Command::Tui {
            config,
            once,
            snapshot_html,
            screen,
            size,
            theme,
            demo,
            ascii,
        } => {
            let (w, h) = size.split_once('x').context("size must be WIDTHxHEIGHT")?;
            let size: (u16, u16) = (
                w.parse().context("invalid width")?,
                h.parse().context("invalid height")?,
            );
            if let Some(path) = snapshot_html {
                hsk_tui::export_html(
                    config,
                    hsk_tui::SnapshotOptions {
                        path,
                        screen,
                        width: size.0,
                        height: size.1,
                        theme,
                        demo,
                        ascii,
                    },
                )
                .await?;
            } else if demo {
                println!(
                    "{}",
                    hsk_tui::demo_text(config, &screen, size, theme, ascii)?
                );
            } else {
                hsk_tui::run_sized(config, once, theme, ascii, screen.parse()?, size).await?;
            }
            return Ok(0);
        }
        Command::Status {
            dir,
            json,
            pretty,
            tsv,
        } => {
            if dir.join("swarm.json").is_file() {
                return swarm::status(
                    &dir,
                    json,
                    tsv || (!pretty && !json && !std::io::stdout().is_terminal()),
                );
            }
            let summary = hsk_super::summarize(dir);
            print_summary(
                &summary,
                json,
                pretty || (!tsv && std::io::stdout().is_terminal()),
            )?;
            return Ok(u8::from(!summary.errors.is_empty()));
        }
        Command::Profiles { home, json } => {
            return profiles::show(home, json, &hsk_sources::Environment::capture());
        }
        _ => {}
    }
    let environment = hsk_sources::Environment::capture();
    let cancel = CancellationToken::new();
    // Install handlers before loading specs or launching any worker.
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut quit = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::quit())?;
    let signal_cancel = cancel.clone();
    let signals = tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {}, _ = terminate.recv() => {},
            _ = hangup.recv() => {}, _ = quit.recv() => {},
        }
        signal_cancel.cancel();
    });
    let result = async {
        let summary = match cli.command {
            Command::Mcp(access) => return access.serve(None, environment, cancel.clone()).await,
            Command::Serve { access, port } => {
                return access.serve(Some(port), environment, cancel.clone()).await;
            }
            Command::Swarm { action } => return action.execute(&environment, cancel.clone()).await,
            Command::Run {
                run,
                mode,
                leaf_bin,
            } => {
                let specs = runner::load_tasks(&run.tasks)?;
                runner::validate_routes(&specs, &environment).await?;
                let worker = runner::leaf_worker(mode, leaf_bin, &specs, &environment)?;
                hsk_super::run_all(run.config(), specs, worker, cancel.clone()).await
            }
            Command::Basalt(args) => {
                let Some(summary) = args.execute(&environment, cancel.clone()).await? else {
                    return Ok(0);
                };
                summary
            }
            Command::OpenCode {
                action,
                opencode_bin,
            } => {
                let Some(summary) = action
                    .execute(executable(&opencode_bin)?, cancel.clone())
                    .await?
                else {
                    return Ok(0);
                };
                summary
            }
            Command::Hermes {
                run,
                profile,
                provider,
                model,
                base_url,
                hermes_bin,
            } => {
                let mut specs = runner::load_tasks(&run.tasks)?;
                if let Some(model) = &model {
                    for spec in &mut specs {
                        spec.route.model = model.clone();
                        spec.validate()?;
                    }
                }
                if provider.as_deref() == Some("custom") {
                    if let Some(url) = &base_url {
                        for spec in &mut specs {
                            spec.route.base_url = url.clone();
                        }
                    }
                    runner::validate_routes(&specs, &environment).await?;
                }
                let worker = runner::hermes_worker(
                    executable(&hermes_bin)?,
                    profile,
                    provider,
                    model,
                    base_url,
                    &specs,
                );
                hsk_super::run_all(run.config(), specs, worker, cancel.clone()).await
            }
            Command::Bench(args) => return bench::run(args, cancel.clone(), &environment).await,
            _ => unreachable!("read-only commands returned above"),
        };
        print_summary(&summary, false, std::io::stdout().is_terminal())?;
        Ok(if succeeded(&summary) {
            0
        } else if cancel.is_cancelled() {
            130
        } else {
            1
        })
    }
    .await;
    signals.abort();
    result
}
