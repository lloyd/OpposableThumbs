//! One turn against the local llama-server, through a tiny non-streaming
//! OpenAI client written here so core keeps no HTTP dependency.  Ignored by
//! default: `cargo test -p thumbs-core --test live -- --ignored`.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{
    ChatRequest, ChatResponse, Model, ModelFactory, Node, NodeOptions, Role, SessionConfig, Tool,
    ToolCall, ToolCx, ToolResult, Usage,
};
use thumbs_proto::{EventKind, ToolSpec};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HOST: &str = "127.0.0.1:8080";

struct Local;

#[async_trait]
impl Model for Local {
    fn name(&self) -> String {
        "gemma-4-e4b".into()
    }
    async fn complete(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse> {
        let messages: Vec<Value> = req
            .messages
            .iter()
            .map(|m| {
                let role = match m.role {
                    Role::System => "system",
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                };
                let mut v = json!({"role": role, "content": m.content});
                if !m.tool_calls.is_empty() {
                    v["tool_calls"] = m
                        .tool_calls
                        .iter()
                        .map(|c| {
                            json!({"id": c.id, "type": "function",
                        "function": {"name": c.name, "arguments": c.arguments}})
                        })
                        .collect();
                }
                if let Some(id) = &m.tool_call_id {
                    v["tool_call_id"] = json!(id);
                }
                v
            })
            .collect();
        let tools: Vec<Value> = req.tools.iter().map(|t| json!({"type": "function",
            "function": {"name": t.name, "description": t.description, "parameters": t.input_schema}})).collect();
        let body = json!({"model": "gemma-4-e4b", "messages": messages, "tools": tools, "max_tokens": 300}).to_string();
        let mut stream = tokio::net::TcpStream::connect(HOST).await?;
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {HOST}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await?;
        let text = String::from_utf8_lossy(&raw);
        let (headers, body) = text
            .split_once("\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("bad response"))?;
        let body = if headers
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            dechunk(body)
        } else {
            body.to_string()
        };
        let v: Value = serde_json::from_str(&body)?;
        let msg = &v["choices"][0]["message"];
        let content = msg["content"].as_str().unwrap_or("").to_string();
        on_delta(&content);
        let tool_calls = msg["tool_calls"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|c| ToolCall {
                        id: c["id"].as_str().unwrap_or("").into(),
                        name: c["function"]["name"].as_str().unwrap_or("").into(),
                        arguments: c["function"]["arguments"].as_str().unwrap_or("{}").into(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let u = &v["usage"];
        Ok(ChatResponse {
            text: content,
            tool_calls,
            usage: Usage {
                prompt: u["prompt_tokens"].as_u64().unwrap_or(0),
                completion: u["completion_tokens"].as_u64().unwrap_or(0),
                cached: u["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            },
            finish: v["choices"][0]["finish_reason"]
                .as_str()
                .unwrap_or("")
                .into(),
            ttft_ms: 0,
            reasoning: msg["reasoning_content"].as_str().unwrap_or("").into(),
        })
    }
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

struct Add;

#[async_trait]
impl Tool for Add {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "add".into(),
            description: "Add two integers and return the sum.".into(),
            input_schema: json!({"type": "object", "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}},
                                 "required": ["a", "b"]}),
            version: 1,
            source: "builtin".into(),
            domains: vec![],
            chest: None,
            keywords: String::new(),
        }
    }
    async fn call(&self, _cx: ToolCx, input: Value) -> ToolResult {
        match (input["a"].as_i64(), input["b"].as_i64()) {
            (Some(a), Some(b)) => ToolResult::ok((a + b).to_string()),
            _ => ToolResult::err("a and b must be integers"),
        }
    }
}

#[tokio::test]
#[ignore = "needs llama-server on 127.0.0.1:8080"]
async fn a_live_turn_calls_a_tool() {
    let factory: ModelFactory = Arc::new(|_| Ok(Arc::new(Local) as Arc<dyn Model>));
    let dir = std::env::temp_dir().join(format!("thumbs-core-live-{}", std::process::id()));
    let node = Node::new(NodeOptions {
        trace_dir: dir.clone(),
        defaults: SessionConfig::default(),
        cwd: std::env::temp_dir(),
        model_factory: factory,
        main_session: true,
    });
    node.register(Arc::new(Add));
    let s = node.open_session(None, None, None).unwrap();
    let summary = node
        .run_turn(
            &s,
            "Use the add tool to add 17 and 25, then tell me the sum.",
        )
        .await
        .unwrap();
    println!("{summary:?}");
    assert_eq!(summary.reason, "done");
    assert!(summary.tokens_in > 0);
    let events = node.events(&s).unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ToolCalled { tool, .. } if tool == "add"))
    );
    assert!(summary.text.contains("42"), "{}", summary.text);
    let _ = std::fs::remove_dir_all(dir);
}
