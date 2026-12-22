use clap::{Parser, Subcommand};
use hsk_leaf::{JsonlSink, ResultFile, run_task_outcome};
use hsk_llm::{ChatClient, ClientConfig};
use hsk_types::TaskSpec;
use std::{
    io::{self, Read, Write},
    path::PathBuf,
};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(version, about = "Run a policy-driven jailed leaf worker")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Run {
        #[arg(long)]
        spec: PathBuf,
        #[arg(long, default_value = "events.jsonl")]
        events: PathBuf,
        #[arg(long, default_value = "result.json")]
        result: PathBuf,
        /// Cancel when the supervising process closes stdin.
        #[arg(long)]
        exit_on_stdin_eof: bool,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    let code = match execute(cli).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("hsk-leaf: {error}");
            1
        }
    };
    eprintln!("EXIT={code}");
    std::process::exit(code);
}

async fn execute(cli: Cli) -> Result<i32, Box<dyn std::error::Error>> {
    let Command::Run {
        spec,
        events,
        result,
        exit_on_stdin_eof,
    } = cli.command;
    let input = std::fs::read_to_string(&spec)?;
    let spec = if spec
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        TaskSpec::from_toml_str(&input)?
    } else {
        TaskSpec::from_json_str(&input)?
    };
    let key = match &spec.route.api_key_env {
        Some(name) => Some(std::env::var(name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("API key environment variable {name:?} is missing or not Unicode"),
            )
        })?),
        None => None,
    };
    let timeout = std::time::Duration::from_secs(spec.limits.wall_clock_secs);
    let client = ChatClient::new(
        &spec.route.base_url,
        key,
        ClientConfig {
            timeout,
            connect_timeout: timeout.min(std::time::Duration::from_secs(10)),
            ..Default::default()
        },
    )?;
    let mut sink = JsonlSink::new(events)?;
    let cancel = CancellationToken::new();
    if exit_on_stdin_eof {
        let stdin_cancel = cancel.clone();
        // A detached OS thread keeps blocking stdin off the current-thread runtime.
        // Unlike Tokio's blocking pool, it is not joined during runtime shutdown;
        // main exits the process after flushing the task result even with stdin open.
        std::thread::Builder::new()
            .name("hsk-stdin".into())
            .spawn(move || {
                let mut stdin = io::stdin().lock();
                let mut buffer = [0; 1024];
                loop {
                    match stdin.read(&mut buffer) {
                        Ok(0) => {
                            stdin_cancel.cancel();
                            break;
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            })?;
    }
    // Register before starting the task, so SIGTERM during the first call is caught.
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let signal_cancel = cancel.clone();
    let signals = tokio::spawn(async move {
        #[cfg(unix)]
        tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        signal_cancel.cancel();
    });
    let hsk_leaf::LeafOutcome {
        result: outcome,
        nudges,
    } = run_task_outcome(spec, &client, &mut sink, cancel).await;
    signals.abort();
    let mut file = std::fs::File::create(result)?;
    serde_json::to_writer_pretty(
        &mut file,
        &ResultFile {
            result: &outcome,
            nudges: &nudges,
        },
    )?;
    file.write_all(b"\n")?;
    file.flush()?;
    if let Some(error) = sink.error() {
        return Err(io::Error::other(format!("event recording failed: {error}")).into());
    }
    if let Some(text) = &outcome.final_text {
        writeln!(io::stdout().lock(), "{text}")?;
    }
    Ok(outcome.status.exit_code())
}
