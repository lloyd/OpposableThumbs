//! Connects to any MCP server, lists its tools as the model would see them,
//! and optionally calls one.  A first argument that looks like a URL is
//! reached over Streamable HTTP, anything else is spawned over stdio.
//!
//! `cargo run -p thumbs-mcp --example mcp_probe -- <command or url> [args...] [--call <tool> <json>]`

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use thumbs_core::{Host, ToolCx, ToolResult};
use thumbs_mcp::{McpServerConfig, connect};
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use tokio_util::sync::CancellationToken;

/// The probe calls MCP tools directly, which never reach back into a node.
struct NoHost;

#[async_trait]
impl Host for NoHost {
    async fn invoke(&self, _: &ToolCx, name: &str, _: Value) -> ToolResult {
        ToolResult::err(format!("the probe has no node to run {name}"))
    }
    fn emit(&self, _: &SessionId, _: Option<Seq>, _: EventKind) -> Seq {
        0
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        _: &str,
        _: &str,
        _: Option<Value>,
    ) -> Result<SessionId> {
        anyhow::bail!("the probe can't spawn agents")
    }
    async fn send(&self, _: &SessionId, _: &str, _: &str) -> Result<()> {
        anyhow::bail!("the probe has no sessions")
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        Vec::new()
    }
    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }
    async fn put_tool(&self, _: ToolSpec, _: ToolSource) -> Result<u32> {
        anyhow::bail!("the probe has no registry")
    }
    fn trace_dir(&self) -> PathBuf {
        PathBuf::new()
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let call = match args.iter().position(|a| a == "--call") {
        Some(at) => {
            let rest = args.split_off(at);
            let tool = rest.get(1).context("--call needs a tool name")?.clone();
            let input: Value = serde_json::from_str(rest.get(2).map_or("{}", String::as_str))?;
            Some((tool, input))
        }
        None => None,
    };
    let first = args
        .first()
        .context("usage: mcp_probe <command or url> [args...] [--call <tool> <json>]")?;
    let cfg = if first.starts_with("http://") || first.starts_with("https://") {
        McpServerConfig {
            name: "probe".into(),
            url: Some(first.clone()),
            ..Default::default()
        }
    } else {
        McpServerConfig {
            name: "probe".into(),
            command: first.clone(),
            args: args[1..].to_vec(),
            ..Default::default()
        }
    };
    let server = connect(&cfg).await?;
    println!(
        "server {} protocol {}",
        server.server_info(),
        server.protocol_version()
    );
    let tools = server.tools();
    for t in &tools {
        let spec = t.spec();
        println!(
            "{}  {}",
            spec.name,
            spec.description.lines().next().unwrap_or_default()
        );
    }
    if let Some((name, input)) = call {
        let tool = tools
            .iter()
            .find(|t| t.spec().name == name)
            .context("no such tool")?;
        let cx = ToolCx {
            session: "probe".into(),
            cwd: std::env::current_dir()?,
            call_seq: 0,
            host: Arc::new(NoHost),
            cancel: CancellationToken::new(),
        };
        let r = tool.call(cx, input).await;
        println!("{} {}", if r.ok { "ok" } else { "error" }, r.content);
    }
    Ok(())
}
