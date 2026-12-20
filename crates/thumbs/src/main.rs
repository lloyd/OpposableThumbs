//! `thumbs`: the binary that wires the crates together.  Alone it's the
//! terminal client, after `claude`, and `-p` or `exec` runs one job; both
//! start the node when it isn't running.  `node` is the node, `run` is one
//! headless turn on a node of its own, `login` and `logout` connect and
//! drop model accounts, `trace`, `tools` and `mcp` look at what's there, and `replay` tries tool designs at
//! recorded decision points.

mod accounts;
mod chat;
mod config;
mod icons;
mod inspect;
mod providers;
mod ratings;
mod replay;
mod run;
mod search;
mod serve;
mod setup;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use config::ConfigFlags;

#[derive(Parser, Debug)]
#[command(
    name = "thumbs",
    version,
    about = "An agent that makes its own tools.  Run it alone for a session, or -p for one job"
)]
struct Cli {
    #[command(flatten)]
    config: ConfigFlags,
    #[command(flatten)]
    chat: chat::ChatArgs,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Runs one job and prints the answer, as `thumbs -p` does
    #[command(visible_alias = "e")]
    Exec(chat::ChatArgs),
    /// Runs a node for clients: HTTP (web UI and WebSocket) or --stdio
    Node(serve::NodeArgs),
    /// One headless turn: assistant text streams to stderr, the answer to stdout
    Run(run::RunArgs),
    /// Connects an Anthropic, OpenAI or Gemini key, or a ChatGPT plan
    Login,
    /// Removes a connected account
    Logout,
    /// Lists the tools a node with this config registers
    Tools(inspect::ToolsArgs),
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
    /// The tool search bench: ranks a node's tools for each `tool_search` request on stdin, with each variant asked for
    Search(search::SearchArgs),
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let r = match cli.cmd {
        None => chat::chat(&cli.config, cli.chat).await,
        Some(Cmd::Exec(a)) => chat::chat(&cli.config, chat::ChatArgs { print: true, ..a }).await,
        Some(cmd) => run_cmd(&cli.config, cmd).await,
    };
    match r {
        Ok(code) => code,
        Err(e) => {
            eprintln!("thumbs: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cmd(config: &ConfigFlags, cmd: Cmd) -> anyhow::Result<ExitCode> {
    match cmd {
        Cmd::Exec(_) => unreachable!("exec runs as a session"),
        Cmd::Node(a) => serve::node(config, a).await.map(|()| ExitCode::SUCCESS),
        Cmd::Run(a) => run::run(config, a).await,
        Cmd::Login => chat::start_with("/login").await,
        Cmd::Logout => chat::start_with("/logout").await,
        Cmd::Tools(a) => inspect::tools(config, a).await.map(|()| ExitCode::SUCCESS),
        Cmd::Trace(c) => inspect::trace(config, c).map(|()| ExitCode::SUCCESS),
        Cmd::Mcp(c) => inspect::mcp(config, c).await.map(|()| ExitCode::SUCCESS),
        Cmd::Replay(c) => replay::replay(config, c).await.map(|()| ExitCode::SUCCESS),
        Cmd::Search(a) => search::search(config, a).await.map(|()| ExitCode::SUCCESS),
    }
}
