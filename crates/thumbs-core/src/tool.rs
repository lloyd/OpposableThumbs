//! The one tool interface (README rule 6).  Frozen: tool crates build against
//! this, so changes are additive only.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use thumbs_proto::{BlobRef, EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use tokio_util::sync::CancellationToken;

/// What a tool hands back to the model: text, and whether it worked.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub ok: bool,
    pub content: String,
    /// What the call did besides answering, for the loop's guards.  A tool
    /// that doesn't say leaves `Effect::None`.
    pub effect: Effect,
}

/// What a call did, as far as the loop's guards care.  Only `ok` can't tell a
/// failing test run from a malformed call, or an edit that moved the work on
/// from one that didn't.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Effect {
    #[default]
    None,
    /// Files changed on disk.
    Changed,
    /// The call ran a command, which may have changed files.  When it
    /// failed (exited nonzero, timed out) that's news about the code, not
    /// about the call.
    Ran,
}

/// Every built-in tool that changes a file's text, by name: the loop's
/// guards need to know a failed edit from a failed look, and a failed call
/// says nothing about what it would have changed.  Trace readers use it too.
pub const FILE_TOOLS: [&str; 5] = ["write", "edit", "edit_lines", "edit_anchor", "apply_patch"];

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        ToolResult {
            ok: true,
            content: content.into(),
            effect: Effect::None,
        }
    }
    pub fn err(content: impl Into<String>) -> Self {
        ToolResult {
            ok: false,
            content: content.into(),
            effect: Effect::None,
        }
    }
    pub fn with(mut self, effect: Effect) -> Self {
        self.effect = effect;
        self
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult;
    /// What the tool runs, as (language, text), for clients to show: a
    /// script's Lua, a command, a prompt.  None for one built into the node.
    fn source(&self) -> Option<(String, String)> {
        None
    }
    /// Removes what keeps the tool across restarts, before it's dropped.
    /// An error says why it stays: one built in is never deleted.
    fn forget(&self) -> Result<(), String> {
        Err("it's built into thumbs".into())
    }
    /// Whether `spec` is cheap to call again.  The registry then keeps a
    /// slim copy, with no input schema, and asks the tool for the whole
    /// spec when a session needs it: tens of thousands of schemas are most
    /// of a big node's memory.
    fn spec_on_demand(&self) -> bool {
        false
    }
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

/// What `ask_secret` shows the user.
#[derive(Clone, Debug)]
pub struct SecretAsk {
    pub connection: String,
    /// `token`, or `cred:<field>`.
    pub name: String,
    pub why: String,
    pub hidden: bool,
}

/// The node, as tools see it.  Implemented by thumbs-core's node.
#[async_trait]
pub trait Host: Send + Sync {
    /// Runs a tool as a child of `parent`'s call, emitting its events.
    async fn invoke(&self, parent: &ToolCx, name: &str, input: Value) -> ToolResult;
    /// Emits an event into a session, returning its sequence number.
    fn emit(&self, session: &SessionId, parent: Option<Seq>, kind: EventKind) -> Seq;
    /// A tool result kept whole when only its start went to the model
    /// (`tools.keep_big_results`), by its id (`r1`, `r2`, ...).
    fn kept(&self, _session: &SessionId, _id: &str) -> Option<String> {
        None
    }
    /// Starts a subagent session under `parent` and gives it `task` (rule 13).
    async fn spawn_agent(
        &self,
        parent: &SessionId,
        name: &str,
        task: &str,
        config: Option<Value>,
    ) -> anyhow::Result<SessionId>;
    /// Starts a subagent under `parent`, gives it `task` and waits for its
    /// reply, which comes back here rather than to `parent`'s inbox.  The
    /// subagent closes once it has answered.  A tool that asks an agent is
    /// how one tier calls the next (E3).
    async fn ask_agent(
        &self,
        parent: &SessionId,
        name: &str,
        task: &str,
        config: Option<Value>,
    ) -> anyhow::Result<String> {
        let _ = (parent, name, task, config);
        anyhow::bail!("this host can't ask agents")
    }
    /// Puts a message in another session's inbox.  `to` is a session id or agent name.
    async fn send(&self, from: &SessionId, to: &str, text: &str) -> anyhow::Result<()>;
    /// Stops and closes `name`, which must be a subagent `parent` started.
    /// Returns its session id.
    async fn stop_agent(&self, parent: &SessionId, name: &str) -> anyhow::Result<SessionId> {
        let _ = (parent, name);
        anyhow::bail!("this host can't stop agents")
    }
    /// Asks the user watching `session` (or the nearest session above it
    /// that someone watches) for a secret, through their client.  `Ok(None)`
    /// when they decline; an error when no client can ask.
    async fn ask_secret(
        &self,
        session: &SessionId,
        ask: SecretAsk,
    ) -> anyhow::Result<Option<String>> {
        let _ = (session, ask);
        anyhow::bail!("no client can ask here")
    }
    /// Asks whoever watches `session` (or the nearest watched session
    /// above it) whether a script may make a write: `what` is the request.
    /// Every client is asked and the first answer decides.  An error when
    /// no client can ask.
    async fn confirm(
        &self,
        session: &SessionId,
        connection: &str,
        what: &str,
    ) -> anyhow::Result<bool> {
        let _ = (session, connection, what);
        anyhow::bail!("no client can ask here")
    }
    fn sessions(&self) -> Vec<SessionInfo>;
    /// Every tool in the registry, whether or not a session has it loaded.
    fn tools(&self) -> Vec<ToolSpec>;
    /// Adds or replaces a tool, returning its new version (rule 8).
    async fn put_tool(&self, spec: ToolSpec, source: ToolSource) -> anyhow::Result<u32>;
    /// Where traces live, for tools that read them.
    fn trace_dir(&self) -> PathBuf;
    /// The environment the client that opened `session` (or the session
    /// above it) runs in, for its commands.  `None` leaves them the node's.
    fn session_env(&self, session: &SessionId) -> Option<Arc<BTreeMap<String, String>>> {
        let _ = session;
        None
    }
    /// Stores a big payload beside the trace (rule 14), for an event to name.
    fn put_blob(&self, bytes: &[u8]) -> BlobRef {
        let _ = bytes;
        BlobRef::new()
    }
}
