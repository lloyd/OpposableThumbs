//! The one tool interface (README rule 6).  Frozen: tool crates build against
//! this, so changes are additive only.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use tokio_util::sync::CancellationToken;

/// What a tool hands back to the model: text, and whether it worked.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub ok: bool,
    pub content: String,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        ToolResult {
            ok: true,
            content: content.into(),
        }
    }
    pub fn err(content: impl Into<String>) -> Self {
        ToolResult {
            ok: false,
            content: content.into(),
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult;
}

/// What a running tool can reach.  `call_seq` is the `tool.called` event this
/// call emitted, so anything the tool causes is traced as its child (rule 7).
#[derive(Clone)]
pub struct ToolCx {
    pub session: SessionId,
    pub cwd: PathBuf,
    pub call_seq: Seq,
    pub host: Arc<dyn Host>,
    pub cancel: CancellationToken,
}

impl ToolCx {
    /// Calls another registered tool as a traced child of this call.
    pub async fn invoke(&self, name: &str, input: Value) -> ToolResult {
        self.host.invoke(self, name, input).await
    }
}

/// The node, as tools see it.  Implemented by thumbs-core's node.
#[async_trait]
pub trait Host: Send + Sync {
    /// Runs a tool as a child of `parent`'s call, emitting its events.
    async fn invoke(&self, parent: &ToolCx, name: &str, input: Value) -> ToolResult;
    /// Emits an event into a session, returning its sequence number.
    fn emit(&self, session: &SessionId, parent: Option<Seq>, kind: EventKind) -> Seq;
    /// Starts a subagent session under `parent` and gives it `task` (rule 13).
    async fn spawn_agent(
        &self,
        parent: &SessionId,
        name: &str,
        task: &str,
        config: Option<Value>,
    ) -> anyhow::Result<SessionId>;
    /// Puts a message in another session's inbox.  `to` is a session id or agent name.
    async fn send(&self, from: &SessionId, to: &str, text: &str) -> anyhow::Result<()>;
    fn sessions(&self) -> Vec<SessionInfo>;
    /// Every tool in the registry, whether or not a session has it loaded.
    fn tools(&self) -> Vec<ToolSpec>;
    /// Adds or replaces a tool, returning its new version (rule 8).
    async fn put_tool(&self, spec: ToolSpec, source: ToolSource) -> anyhow::Result<u32>;
    /// Where traces live, for tools that read them.
    fn trace_dir(&self) -> PathBuf;
}
