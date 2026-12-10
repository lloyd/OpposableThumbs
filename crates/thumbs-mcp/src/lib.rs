//! MCP servers as a tool source (README rule 6).  [`connect`] starts or
//! reaches a server, runs the MCP handshake and lists its tools, and
//! [`McpServer::tools`] hands them out as ordinary [`Tool`] values, so the
//! registry and the model can't tell them from built-ins.

mod http;
mod rpc;
mod stdio;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;
use tokio::io::{AsyncRead, AsyncWrite};

use rpc::{LineClient, Transport};
use stdio::StderrTail;

/// The version we ask for.  Servers that only know an older one answer with
/// it, and we accept any version in [`SUPPORTED`].
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Versions whose `tools/list` and `tools/call` we understand.
pub const SUPPORTED: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// How long a server gets to answer the handshake and each page of its tool
/// list.  Generous, because servers started through package runners often
/// download themselves on first use.
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Tool names the model sees are capped here, the common limit across model APIs.
const MAX_NAME: usize = 64;

/// One MCP server to use.  With `url` set it's reached over Streamable HTTP
/// and `command`, `args` and `env` are ignored.  Otherwise `command` is
/// spawned with `args`, its environment extended by `env`, and spoken to over
/// stdio.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// A connected server.  Cloning is cheap, and the connection (and a stdio
/// server's process) lives until the last clone and the last of its tools
/// are dropped.
#[derive(Clone)]
pub struct McpServer {
    inner: Arc<Inner>,
}

struct Inner {
    name: String,
    transport: Box<dyn Transport>,
    protocol: String,
    server_info: Value,
    instructions: Option<String>,
    stderr: Option<StderrTail>,
    tools: Vec<RemoteTool>,
}

/// A tool as the server named it, and the spec we show the model.
#[derive(Clone)]
struct RemoteTool {
    remote: String,
    spec: ToolSpec,
}

/// Starts or reaches the server `cfg` describes, runs the handshake and
/// lists its tools.  Errors say what to check.
pub async fn connect(cfg: &McpServerConfig) -> Result<McpServer> {
    if cfg.name.is_empty() {
        bail!("an MCP server config needs a name");
    }
    if let Some(url) = &cfg.url {
        let client = http::HttpClient::new(&cfg.name, url)?;
        return McpServer::start(&cfg.name, Box::new(client), None).await;
    }
    if cfg.command.is_empty() {
        bail!(
            "MCP server '{}' needs a command to run or a url to reach",
            cfg.name
        );
    }
    let (client, stderr) = stdio::spawn(cfg)?;
    McpServer::start(&cfg.name, Box::new(client), Some(stderr)).await
}

/// Speaks MCP's stdio framing over any pair of streams, such as an
/// in-process server on a duplex pipe.
pub async fn connect_io<R, W>(name: &str, reader: R, writer: W) -> Result<McpServer>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let client = LineClient::new(name, reader, writer, None, None);
    McpServer::start(name, Box::new(client), None).await
}

impl McpServer {
    async fn start(
        name: &str,
        transport: Box<dyn Transport>,
        stderr: Option<StderrTail>,
    ) -> Result<McpServer> {
        let init = setup(
            name,
            "initialize",
            transport.request(
                transport.next_id(),
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "opposablethumbs", "version": env!("CARGO_PKG_VERSION")},
                }),
            ),
        )
        .await?;
        let protocol = init
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !SUPPORTED.contains(&protocol.as_str()) {
            bail!(
                "MCP server '{name}' speaks protocol version '{protocol}', and this client knows {}; upgrade one of them",
                SUPPORTED.join(", ")
            );
        }
        transport.negotiated(&protocol);
        transport
            .notify("notifications/initialized", json!({}))
            .await?;
        let listed = list_tools(name, transport.as_ref()).await?;
        Ok(McpServer {
            inner: Arc::new(Inner {
                name: name.to_string(),
                protocol,
                server_info: init.get("serverInfo").cloned().unwrap_or(Value::Null),
                instructions: init
                    .get("instructions")
                    .and_then(Value::as_str)
                    .map(String::from),
                tools: specs(name, &listed),
                transport,
                stderr,
            }),
        })
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// The protocol version the server and this client settled on.
    pub fn protocol_version(&self) -> &str {
        &self.inner.protocol
    }

    /// The server's `serverInfo`, such as its name and version.
    pub fn server_info(&self) -> &Value {
        &self.inner.server_info
    }

    /// What the server says about using it, if anything.
    pub fn instructions(&self) -> Option<&str> {
        self.inner.instructions.as_deref()
    }

    /// The end of a stdio server's stderr, empty for other transports.
    pub fn stderr_tail(&self) -> String {
        self.inner
            .stderr
            .as_ref()
            .map(StderrTail::text)
            .unwrap_or_default()
    }

    /// The server's tools as listed at connect time, named
    /// `<server>__<tool>` with source `mcp:<server>`.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.inner
            .tools
            .iter()
            .map(|t| {
                Arc::new(McpTool {
                    remote: t.remote.clone(),
                    spec: t.spec.clone(),
                    server: self.inner.clone(),
                }) as Arc<dyn Tool>
            })
            .collect()
    }

    /// Asks the server for its tools again, for servers whose list changes.
    pub async fn list_tools(&self) -> Result<Vec<Arc<dyn Tool>>> {
        let listed = list_tools(&self.inner.name, self.inner.transport.as_ref()).await?;
        Ok(specs(&self.inner.name, &listed)
            .into_iter()
            .map(|t| {
                Arc::new(McpTool {
                    remote: t.remote,
                    spec: t.spec,
                    server: self.inner.clone(),
                }) as Arc<dyn Tool>
            })
            .collect())
    }
}

async fn setup(name: &str, what: &str, fut: impl Future<Output = Result<Value>>) -> Result<Value> {
    tokio::time::timeout(SETUP_TIMEOUT, fut).await.with_context(|| {
        format!(
            "MCP server '{name}' didn't answer {what} within {}s; check that it speaks MCP on this transport",
            SETUP_TIMEOUT.as_secs()
        )
    })?
}

async fn list_tools(name: &str, transport: &dyn Transport) -> Result<Vec<Value>> {
    let mut tools = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    loop {
        let params = match &cursor {
            Some(c) => json!({"cursor": c}),
            None => json!({}),
        };
        let page = setup(
            name,
            "tools/list",
            transport.request(transport.next_id(), "tools/list", params),
        )
        .await?;
        if let Some(Value::Array(list)) = page.get("tools") {
            tools.extend(list.iter().cloned());
        }
        match page.get("nextCursor").and_then(Value::as_str) {
            // A server that hands back a cursor it already gave would page forever.
            Some(next) if seen.insert(next.to_string()) => cursor = Some(next.to_string()),
            _ => return Ok(tools),
        }
    }
}

fn specs(server: &str, listed: &[Value]) -> Vec<RemoteTool> {
    let mut taken = HashSet::new();
    listed
        .iter()
        .filter_map(|t| {
            let remote = t.get("name")?.as_str()?.to_string();
            let mut name = tool_name(server, &remote);
            if !taken.insert(name.clone()) {
                name = hashed(&name, &remote);
                taken.insert(name.clone());
            }
            let description = t
                .get("description")
                .or_else(|| t.get("title"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let input_schema = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            Some(RemoteTool {
                remote,
                spec: ToolSpec {
                    name,
                    description,
                    input_schema,
                    version: 1,
                    source: format!("mcp:{server}"),
                    domains: Vec::new(),
                    chest: None,
                    keywords: String::new(),
                },
            })
        })
        .collect()
}

/// `<server>__<tool>`, with anything outside `[a-zA-Z0-9_-]` turned into `_`
/// and long names cut with a hash suffix, so two long tools stay distinct.
pub fn tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let name = format!("{}__{}", clean(server), clean(tool));
    if name.len() <= MAX_NAME {
        name
    } else {
        hashed(&name, &format!("{server}\0{tool}"))
    }
}

fn hashed(name: &str, key: &str) -> String {
    // FNV-1a: stable across builds and platforms, which std's hasher isn't.
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
    });
    let suffix = format!("_{:08x}", hash as u32);
    let keep = name.len().min(MAX_NAME - suffix.len());
    format!("{}{suffix}", &name[..keep])
}

struct McpTool {
    remote: String,
    spec: ToolSpec,
    server: Arc<Inner>,
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let arguments = match input {
            Value::Null => json!({}),
            Value::Object(_) => input,
            other => {
                return ToolResult::err(format!(
                    "{} takes a JSON object, not {other}",
                    self.spec.name
                ));
            }
        };
        let transport = self.server.transport.as_ref();
        let id = transport.next_id();
        let call = transport.request(
            id,
            "tools/call",
            json!({"name": self.remote, "arguments": arguments}),
        );
        tokio::select! {
            r = call => match r {
                Ok(result) => render(&result),
                Err(e) => ToolResult::err(e.to_string()),
            },
            _ = cx.cancel.cancelled() => {
                let _ = transport
                    .notify("notifications/cancelled", json!({"requestId": id, "reason": "cancelled by the session"}))
                    .await;
                ToolResult::err(format!("{} was cancelled", self.spec.name))
            }
        }
    }
}

/// A `tools/call` result as text for the model: text blocks joined, other
/// blocks described in a line, and `isError` mapped to a failed result.
pub fn render(result: &Value) -> ToolResult {
    let parts: Vec<String> = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(block)
        .collect();
    let mut text = parts.join("\n");
    if text.is_empty()
        && let Some(s) = result.get("structuredContent")
    {
        text = s.to_string();
    }
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        if text.is_empty() {
            text = "the tool reported an error and gave no details".to_string();
        }
        return ToolResult::err(text);
    }
    ToolResult::ok(text)
}

fn block(b: &Value) -> Option<String> {
    let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default();
    match s("type") {
        "text" => Some(s("text").to_string()),
        kind @ ("image" | "audio") => {
            let bytes = s("data").len() * 3 / 4;
            Some(format!("[{kind}: {}, about {bytes} bytes]", s("mimeType")))
        }
        "resource" => {
            let r = b.get("resource")?;
            match r.get("text").and_then(Value::as_str) {
                Some(t) => Some(t.to_string()),
                None => Some(format!(
                    "[resource: {}]",
                    r.get("uri").and_then(Value::as_str).unwrap_or("?")
                )),
            }
        }
        "resource_link" => Some(
            format!("[resource link: {} {}]", s("uri"), s("name"))
                .trim_end()
                .to_string(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_prefixed_and_sanitized() {
        assert_eq!(
            tool_name("time", "get_current_time"),
            "time__get_current_time"
        );
        assert_eq!(
            tool_name("my.server", "do thing/now"),
            "my_server__do_thing_now"
        );
        let long = tool_name("server", &"x".repeat(100));
        assert_eq!(long.len(), MAX_NAME);
        assert!(long.starts_with("server__xxx"));
        assert_ne!(long, tool_name("server", &"x".repeat(101)));
    }

    #[test]
    fn colliding_names_get_distinct_specs() {
        let listed = vec![json!({"name": "a.b"}), json!({"name": "a_b"})];
        let s = specs("srv", &listed);
        assert_eq!(s[0].spec.name, "srv__a_b");
        assert_ne!(s[1].spec.name, s[0].spec.name);
        assert_eq!(s[1].remote, "a_b");
        assert_eq!(s[0].spec.source, "mcp:srv");
        assert_eq!(s[0].spec.input_schema, json!({"type": "object"}));
    }

    #[test]
    fn render_joins_text_and_maps_errors() {
        let ok = render(
            &json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}),
        );
        assert_eq!(ok, ToolResult::ok("a\nb"));
        let err = render(&json!({"content": [{"type": "text", "text": "bad"}], "isError": true}));
        assert_eq!(err, ToolResult::err("bad"));
        let structured = render(&json!({"content": [], "structuredContent": {"n": 1}}));
        assert_eq!(structured, ToolResult::ok("{\"n\":1}"));
        let image = render(
            &json!({"content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"}]}),
        );
        assert_eq!(image.content, "[image: image/png, about 3 bytes]");
    }

    #[test]
    fn config_reads_with_defaults() {
        let c: McpServerConfig =
            serde_json::from_str(r#"{"name":"time","command":"mcp-server-time"}"#).unwrap();
        assert_eq!(c.command, "mcp-server-time");
        assert!(c.args.is_empty() && c.env.is_empty() && c.url.is_none());
    }
}
