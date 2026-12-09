//! A host that records what tools ask of it, so tool tests need no node.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use thumbs_core::{Host, ToolCx, ToolResult};
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, SessionState, ToolSource, ToolSpec};
use tokio_util::sync::CancellationToken;

pub type Spawned = (SessionId, String, String, Option<Value>);

#[derive(Default)]
pub struct MockHost {
    pub spawned: Mutex<Vec<Spawned>>,
    pub sent: Mutex<Vec<(SessionId, String, String)>>,
    pub put: Mutex<Vec<(ToolSpec, ToolSource)>>,
    pub emitted: Mutex<Vec<EventKind>>,
    pub sessions: Mutex<Vec<SessionInfo>>,
    pub fail_send: bool,
    /// Where `trace_dir` points, `/tmp/traces` if unset.
    pub trace_dir: Option<PathBuf>,
}

pub fn session(
    id: &str,
    parent: Option<&str>,
    name: Option<&str>,
    state: SessionState,
) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        cwd: "/tmp".into(),
        model: "fake".into(),
        state,
        parent: parent.map(Into::into),
        name: name.map(Into::into),
        created_at: "2026-12-04T00:00:00.000Z".into(),
        last_seq: 0,
        work: Default::default(),
    }
}

#[async_trait]
impl Host for MockHost {
    async fn invoke(&self, _parent: &ToolCx, name: &str, input: Value) -> ToolResult {
        ToolResult::ok(format!("{name} {input}"))
    }

    fn emit(&self, _session: &SessionId, _parent: Option<Seq>, kind: EventKind) -> Seq {
        let mut e = self.emitted.lock().unwrap();
        e.push(kind);
        e.len() as Seq
    }

    async fn spawn_agent(
        &self,
        parent: &SessionId,
        name: &str,
        task: &str,
        config: Option<Value>,
    ) -> anyhow::Result<SessionId> {
        self.spawned
            .lock()
            .unwrap()
            .push((parent.clone(), name.into(), task.into(), config));
        Ok(format!("{parent}.{name}"))
    }

    async fn send(&self, from: &SessionId, to: &str, text: &str) -> anyhow::Result<()> {
        if self.fail_send {
            anyhow::bail!("no session or agent named {to}");
        }
        self.sent
            .lock()
            .unwrap()
            .push((from.clone(), to.into(), text.into()));
        Ok(())
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        self.sessions.lock().unwrap().clone()
    }

    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    async fn put_tool(&self, spec: ToolSpec, source: ToolSource) -> anyhow::Result<u32> {
        let mut put = self.put.lock().unwrap();
        put.push((spec, source));
        Ok(put.len() as u32)
    }

    fn trace_dir(&self) -> PathBuf {
        self.trace_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("/tmp/traces"))
    }
}

pub fn cx_with(cwd: &Path, host: Arc<MockHost>) -> ToolCx {
    ToolCx {
        session: "s1".into(),
        cwd: cwd.to_path_buf(),
        call_seq: 7,
        host,
        cancel: CancellationToken::new(),
    }
}

pub fn cx(cwd: &Path) -> ToolCx {
    cx_with(cwd, Arc::new(MockHost::default()))
}
