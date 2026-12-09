//! `thumbs`: the binary that wires the crates together.  `node` serves
//! clients, `run` is one headless turn, `attach` is a line client,
//! `trace`, `tools` and `mcp` look at what's there, and `replay` tries
//! tool designs at recorded decision points.

mod attach;
mod config;
mod inspect;
mod onboard;
mod replay;
mod run;
mod serve;
mod setup;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use config::ConfigFlags;

#[derive(Parser, Debug)]
#[command(
    name = "thumbs",
    version,
    about = "A tiny tool harness: a node, headless runs and traces"
)]
struct Cli {
    #[command(flatten)]
    config: ConfigFlags,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Runs a node for clients: HTTP (web UI and WebSocket) or --stdio
    Node(serve::NodeArgs),
    /// One headless turn: assistant text streams to stderr, the answer to stdout
    Run(run::RunArgs),
    /// A plain line client for a running node
    Attach(attach::AttachArgs),
    /// Lists the tools a node with this config registers
    Tools(inspect::ToolsArgs),
    /// First run: checks an API key from stdin, keeps it in the keychain and
    /// writes a config for it
    Setup(onboard::SetupArgs),
    /// Reads traces
    #[command(subcommand)]
    Trace(inspect::TraceCmd),
    /// MCP servers from the config
    #[command(subcommand)]
    Mcp(inspect::McpCmd),
    /// The tool design bench: asks the model again at recorded decision
    /// points with another prompt and tool set, and scores the calls
    #[command(subcommand)]
    Replay(replay::ReplayCmd),
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let r = match cli.cmd {
        Cmd::Node(a) => serve::node(&cli.config, a)
            .await
            .map(|()| ExitCode::SUCCESS),
        Cmd::Run(a) => run::run(&cli.config, a).await,
        Cmd::Attach(a) => attach::attach(a).await.map(|()| ExitCode::SUCCESS),
        Cmd::Tools(a) => inspect::tools(&cli.config, a)
            .await
            .map(|()| ExitCode::SUCCESS),
        Cmd::Setup(a) => onboard::setup(cli.config.config.as_deref(), a).await,
        Cmd::Trace(c) => inspect::trace(&cli.config, c).map(|()| ExitCode::SUCCESS),
        Cmd::Mcp(c) => inspect::mcp(&cli.config, c)
            .await
            .map(|()| ExitCode::SUCCESS),
        Cmd::Replay(c) => replay::replay(&cli.config, c)
            .await
            .map(|()| ExitCode::SUCCESS),
    };
    match r {
        Ok(code) => code,
        Err(e) => {
            eprintln!("thumbs: {e:#}");
            ExitCode::FAILURE
        }
    }
}
