use clap::Parser;
use hsk_mock::{MockConfig, MockServer};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "OpenAI-compatible scripted loopback mock", version)]
struct Args {
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// JSON array of ScriptResponse values.
    #[arg(long)]
    script: Option<PathBuf>,
    #[arg(long, default_value_t = 0)]
    latency_ms: u64,
    #[arg(long, default_value_t = 0)]
    tokens_per_second: u32,
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let mut cfg = MockConfig {
        latency_ms: args.latency_ms,
        tokens_per_second: args.tokens_per_second,
        ..Default::default()
    };
    if let Some(path) = args.script {
        cfg.script = serde_json::from_slice(&std::fs::read(path)?)?;
    }
    let server = MockServer::start_on_port(cfg, args.port).await?;
    println!("{}", server.base_url());
    tokio::signal::ctrl_c().await?;
    Ok(())
}
