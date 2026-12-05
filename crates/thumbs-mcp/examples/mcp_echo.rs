//! A tiny MCP server over stdio with two tools, `echo {text}` and
//! `add {a, b}`, for testing thumbs-mcp and as a reference for the protocol.
//!
//! `--protocol <version>` answers `initialize` with that version whatever the
//! client asks, to exercise version fallback.  `--page-size <n>` splits
//! `tools/list` into pages of `n`, to exercise cursors.  `echo` also takes an
//! optional `delay_ms`, so tests can make calls finish out of order.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub protocol: Option<String>,
    pub page_size: Option<usize>,
}

impl Options {
    pub fn from_args(mut args: impl Iterator<Item = String>) -> Options {
        let mut o = Options::default();
        while let Some(a) = args.next() {
            match a.as_str() {
                "--protocol" => o.protocol = args.next(),
                "--page-size" => o.page_size = args.next().and_then(|n| n.parse().ok()),
                _ => {}
            }
        }
        o
    }
}

/// Serves MCP on a pair of streams until the input ends and every call has
/// answered.  Each `tools/call` runs on its own task, so slow calls don't hold
/// up fast ones.  The output stays owned by this future, so dropping it closes
/// the stream the way a crashed server would.
pub async fn serve<R, W>(opts: Options, input: R, mut output: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let mut lines = BufReader::new(input).lines();
    let mut reading = true;
    let mut owed = 0usize;
    while reading || owed > 0 {
        tokio::select! {
            line = lines.next_line(), if reading => {
                let Ok(Some(line)) = line else {
                    reading = false;
                    continue;
                };
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    owed += 1;
                    let _ = tx.send(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}));
                    continue;
                };
                let (Some(id), Some(method)) = (msg.get("id").cloned(), msg.get("method").and_then(Value::as_str)) else {
                    continue;
                };
                let method = method.to_string();
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let (opts, tx) = (opts.clone(), tx.clone());
                owed += 1;
                tokio::spawn(async move {
                    let reply = match answer(&opts, &method, &params).await {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err((code, message)) => {
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                        }
                    };
                    let _ = tx.send(reply);
                });
            }
            Some(msg) = rx.recv() => {
                owed -= 1;
                let line = format!("{msg}\n");
                if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err() {
                    return;
                }
            }
        }
    }
}

/// The result, or the JSON-RPC error code and message, for one request.
pub async fn answer(opts: &Options, method: &str, params: &Value) -> Result<Value, (i64, String)> {
    match method {
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let version = match &opts.protocol {
                Some(v) => v.clone(),
                None if VERSIONS.contains(&asked) => asked.to_string(),
                None => VERSIONS[0].to_string(),
            };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mcp_echo", "version": "0.1.0"},
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(list(opts, params)),
        "tools/call" => call(params).await,
        _ => Err((-32601, format!("method not found: {method}"))),
    }
}

fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "echo",
            "description": "Says the text back.",
            "inputSchema": {
                "type": "object",
                "properties": {"text": {"type": "string"}, "delay_ms": {"type": "integer"}},
                "required": ["text"],
            },
        }),
        json!({
            "name": "add",
            "description": "Adds two numbers.",
            "inputSchema": {
                "type": "object",
                "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                "required": ["a", "b"],
            },
        }),
    ]
}

fn list(opts: &Options, params: &Value) -> Value {
    let all = tools();
    let Some(size) = opts.page_size.filter(|n| *n > 0) else {
        return json!({"tools": all});
    };
    let start: usize = params
        .get("cursor")
        .and_then(Value::as_str)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let end = (start + size).min(all.len());
    let mut page = json!({"tools": all[start.min(end)..end]});
    if end < all.len() {
        page["nextCursor"] = json!(end.to_string());
    }
    page
}

async fn call(params: &Value) -> Result<Value, (i64, String)> {
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let text = |t: String, is_error: bool| json!({"content": [{"type": "text", "text": t}], "isError": is_error});
    match params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "echo" => {
            if let Some(ms) = args.get("delay_ms").and_then(Value::as_u64) {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            match args.get("text").and_then(Value::as_str) {
                Some(t) => Ok(text(t.to_string(), false)),
                None => Ok(text("echo needs a string `text`".to_string(), true)),
            }
        }
        "add" => match (
            args.get("a").and_then(Value::as_f64),
            args.get("b").and_then(Value::as_f64),
        ) {
            (Some(a), Some(b)) => Ok(text((a + b).to_string(), false)),
            _ => Ok(text("add needs numbers `a` and `b`".to_string(), true)),
        },
        other => Err((-32602, format!("unknown tool: {other}"))),
    }
}

#[tokio::main]
async fn main() {
    let opts = Options::from_args(std::env::args().skip(1));
    eprintln!("mcp_echo: ready on stdio");
    serve(opts, tokio::io::stdin(), tokio::io::stdout()).await;
}
