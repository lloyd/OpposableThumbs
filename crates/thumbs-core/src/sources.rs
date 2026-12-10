//! The smallest tool sources core needs on its own: the text-tool helper
//! (rule 9) and runners for a client's `tools.put` (shell commands and
//! prompts).  Richer sources (MCP, WASM) live in their own crates.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_proto::{ToolSource, ToolSpec};
use tokio::io::AsyncWriteExt;

use crate::model::{ChatMessage, ChatRequest, Model, Role};
use crate::tool::{Tool, ToolCx, ToolResult};

type TextFn = dyn Fn(ToolCx, String, String) -> Pin<Box<dyn Future<Output = ToolResult> + Send>>
    + Send
    + Sync;

struct TextTool {
    spec: ToolSpec,
    f: Box<TextFn>,
}

#[async_trait]
impl Tool for TextTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let Some(text) = input.get("text").and_then(Value::as_str) else {
            return ToolResult::err(
                "missing \"text\": a text tool takes {\"text\", \"respond_with\"}",
            );
        };
        let respond_with = input
            .get("respond_with")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        (self.f)(cx, text.to_string(), respond_with).await
    }
}

/// The input schema every text tool shares.
pub fn text_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "text": {"type": "string", "description": "The request, in words"},
            "respond_with": {"type": "string", "description": "What you want back, such as \"one sentence\""}
        },
        "required": ["text"]
    })
}

/// Turns `f(cx, text, respond_with)` into a tool taking `{text, respond_with}`
/// and returning text (rule 9).
pub fn text_tool<F, Fut>(name: &str, description: &str, f: F) -> Arc<dyn Tool>
where
    F: Fn(ToolCx, String, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ToolResult> + Send + 'static,
{
    let spec = ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema: text_schema(),
        version: 1,
        source: "builtin".into(),
        domains: vec![],
        chest: None,
        keywords: String::new(),
    };
    Arc::new(TextTool {
        spec,
        f: Box::new(move |cx, t, r| Box::pin(f(cx, t, r))),
    })
}

/// A shell command: the input arrives as JSON on stdin, stdout is the result.
pub struct CommandTool {
    pub spec: ToolSpec,
    pub command: String,
}

#[async_trait]
impl Tool for CommandTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn source(&self) -> Option<(String, String)> {
        Some(("sh".into(), self.command.clone()))
    }
    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&self.command)
            .current_dir(&cx.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return ToolResult::err(format!("could not start `{}`: {e}", self.command)),
        };
        if let Some(mut stdin) = child.stdin.take() {
            // A command that ignores stdin closes the pipe early, which is fine.
            let _ = stdin.write_all(input.to_string().as_bytes()).await;
        }
        let out = tokio::select! {
            out = child.wait_with_output() => out,
            _ = cx.cancel.cancelled() => return ToolResult::err("cancelled"),
        };
        match out {
            Ok(o) if o.status.success() => ToolResult::ok(String::from_utf8_lossy(&o.stdout)),
            Ok(o) => ToolResult::err(format!(
                "exit {}\n{}{}",
                o.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            )),
            Err(e) => ToolResult::err(format!("`{}` failed: {e}", self.command)),
        }
    }
}

/// A text tool answered by a model with a fixed prompt.
pub fn prompt_tool(spec: ToolSpec, prompt: String, model: Arc<dyn Model>) -> Arc<dyn Tool> {
    let prompt = Arc::new(prompt);
    let tool = text_tool(
        &spec.name,
        &spec.description,
        move |_cx, text, respond_with| {
            let (prompt, model) = (prompt.clone(), model.clone());
            async move {
                let ask = if respond_with.is_empty() {
                    text
                } else {
                    format!("{text}\n\nRespond with: {respond_with}")
                };
                let req = ChatRequest {
                    messages: vec![
                        ChatMessage::new(Role::System, prompt.as_str()),
                        ChatMessage::new(Role::User, ask),
                    ],
                    tools: vec![],
                };
                match model.complete(&req, &mut |_: &str| {}).await {
                    Ok(r) => ToolResult::ok(r.text),
                    Err(e) => ToolResult::err(format!("model failed: {e}")),
                }
            }
        },
    );
    Arc::new(Respec { spec, inner: tool })
}

/// Keeps a client's spec (version, domains, source) on a wrapped tool.
struct Respec {
    spec: ToolSpec,
    inner: Arc<dyn Tool>,
}

#[async_trait]
impl Tool for Respec {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    fn source(&self) -> Option<(String, String)> {
        self.inner.source()
    }
    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        self.inner.call(cx, input).await
    }
}

/// Builds a tool for `tools.put` when no put hook is set.  `model` answers
/// prompt tools.
pub fn default_put(
    mut spec: ToolSpec,
    source: ToolSource,
    model: impl FnOnce() -> anyhow::Result<Arc<dyn Model>>,
) -> anyhow::Result<Arc<dyn Tool>> {
    match source {
        ToolSource::Command { command } => {
            if spec.source.is_empty() {
                spec.source = "script".into();
            }
            Ok(Arc::new(CommandTool { spec, command }))
        }
        ToolSource::Prompt { prompt } => {
            if spec.source.is_empty() {
                spec.source = "prompt".into();
            }
            if spec.input_schema.is_null() {
                spec.input_schema = text_schema();
            }
            Ok(prompt_tool(spec, prompt, model()?))
        }
        ToolSource::Script { adapter, .. } => {
            anyhow::bail!("no adapter {adapter} is loaded on this node")
        }
        ToolSource::Code { .. } => anyhow::bail!("this node has no code mode"),
    }
}
