//! What the loop needs from a model.  Frozen like `tool.rs`: changes are
//! additive only, fields that default when a trace or client leaves them out.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thumbs_proto::ToolSpec;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON text as the model produced it, possibly malformed.
    pub arguments: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// What an assistant turn thought before it answered.  Reasoning models
    /// are trained to see their earlier thinking within a turn, and without
    /// it a small model plans every step from scratch.  The loop decides
    /// whether it goes back (`SessionConfig::reasoning`); a client sends it
    /// the way its server expects.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reasoning: String,
}

impl ChatMessage {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        ChatMessage {
            role,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: None,
            reasoning: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChatRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub prompt: u64,
    pub completion: u64,
    pub cached: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChatResponse {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub finish: String,
    pub ttft_ms: u64,
    /// The reasoning the model streamed, kept so the trace has it and the
    /// loop can send it back.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reasoning: String,
}

/// A model call whose stream broke after it started.  The request was fine,
/// so asking again usually works; a client returns this so the loop can tell
/// it from a request the server refused.
#[derive(Debug)]
pub struct StreamBroke(pub String);

impl std::fmt::Display for StreamBroke {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StreamBroke {}

#[async_trait]
pub trait Model: Send + Sync {
    fn name(&self) -> String;
    /// Streams a completion, calling `on_delta` with each piece of text.
    /// Dropping the future cancels the request.
    async fn complete(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse>;
}
