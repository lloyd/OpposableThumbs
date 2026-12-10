//! The builder's tools on their own: starting the builder, and a bad write
//! leaving the adapter that worked.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use thumbs_core::{Host, Tool, ToolCx, ToolResult};
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use thumbs_script::auth::MemVault;
use thumbs_script::capture::{Exchange, Put, Store};
use thumbs_script::fake::FakeNet;
use thumbs_script::learn::{Learn, tools};
use thumbs_script::tool::Adapters;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Rec {
    spawned: Mutex<Vec<(String, String, Option<Json>)>>,
    put: Mutex<Vec<(String, ToolSource)>>,
}

#[async_trait]
impl Host for Rec {
    async fn invoke(&self, _: &ToolCx, name: &str, _: Json) -> ToolResult {
        ToolResult::err(format!("no {name}"))
    }
    fn emit(&self, _: &SessionId, _: Option<Seq>, _: EventKind) -> Seq {
        0
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        name: &str,
        task: &str,
        config: Option<Json>,
    ) -> anyhow::Result<SessionId> {
        self.spawned
            .lock()
            .unwrap()
            .push((name.into(), task.into(), config));
        Ok(format!("main.{name}"))
    }
    async fn send(&self, _: &SessionId, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        vec![]
    }
    fn tools(&self) -> Vec<ToolSpec> {
        vec![]
    }
    async fn put_tool(&self, spec: ToolSpec, source: ToolSource) -> anyhow::Result<u32> {
        self.put.lock().unwrap().push((spec.name, source));
        Ok(1)
    }
    fn trace_dir(&self) -> PathBuf {
        "/tmp".into()
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    root: PathBuf,
    host: Arc<Rec>,
    tools: Vec<Arc<dyn Tool>>,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let captures = Arc::new(Store::new(root.join("captures")));
    let ex = Exchange {
        method: "GET".into(),
        url: "https://app.example.com/api/me".into(),
        status: 200,
        response_body: Some(r#"{"name": "Sam"}"#.into()),
        ..Exchange::default()
    };
    captures
        .put(Put {
            capture: "club".into(),
            exchange: ex,
        })
        .unwrap();
    let learn = Learn {
        adapters: Adapters::default(),
        dir: root.join("adapters"),
        captures,
        vault: Arc::new(MemVault::default()),
        net: Arc::new(FakeNet::new(vec![])),
        sign_in: Default::default(),
        research: None,
        ask: None,
    };
    Setup {
        _dir: dir,
        root,
        host: Arc::default(),
        tools: tools(Arc::new(learn)),
    }
}

impl Setup {
    async fn call(&self, name: &str, input: Json) -> ToolResult {
        let t = self.tools.iter().find(|t| t.spec().name == name).unwrap();
        let cx = ToolCx {
            session: "main".into(),
            cwd: "/tmp".into(),
            call_seq: 1,
            host: self.host.clone(),
            cancel: CancellationToken::new(),
        };
        t.call(cx, input).await
    }
}

#[tokio::test]
async fn learning_starts_a_builder_with_the_capture_the_goal_and_its_tools() {
    let s = setup();
    let r = s
        .call(
            "adapter_learn",
            json!({"capture": "club", "goal": "when is the next game?"}),
        )
        .await;
    assert!(r.ok, "{}", r.content);
    let (name, task, config) = s.host.spawned.lock().unwrap()[0].clone();
    let cfg = config.unwrap();
    assert_eq!(name, "builder_club");
    assert!(
        task.contains("The capture is club (1 exchanges). The goal: when is the next game?"),
        "{task}"
    );
    assert_eq!(
        cfg["tools"]["start"],
        json!([
            "api_map",
            "adapter_ops",
            "capture_read",
            "adapter_write",
            "adapter_test",
            "run"
        ])
    );
    assert_eq!(cfg["budget"]["turns"], 3, "the builder can't run forever");
    let r = s
        .call("adapter_learn", json!({"capture": "nope", "goal": "x"}))
        .await;
    assert!(
        !r.ok && r.content.contains("no capture nope"),
        "{}",
        r.content
    );
}

#[tokio::test]
async fn a_bad_write_keeps_the_adapter_that_worked() {
    let s = setup();
    let good = r#"return {name = "club", hosts = {"app.example.com"}, base_url = "https://app.example.com",
                          operations = {me = {path = "/api/me"}}}"#;
    let r = s
        .call("adapter_write", json!({"name": "club", "manifest": good}))
        .await;
    assert_eq!(
        r.content,
        "Saved and loaded club: club_me. Test with adapter_test."
    );
    assert!(s.root.join("adapters/club/fixtures.json").is_file());
    assert_eq!(s.host.put.lock().unwrap()[0].0, "club_me");

    for (manifest, why) in [
        ("return {name = 'other', hosts = {}}", "must be \"club\""),
        ("return {", "club"),
        (
            "return {name = 'club', hosts = {}, tools = {t = {}}}",
            "t.lua",
        ),
    ] {
        let r = s
            .call(
                "adapter_write",
                json!({"name": "club", "manifest": manifest}),
            )
            .await;
        assert!(
            !r.ok && r.content.contains(why),
            "{manifest}: {}",
            r.content
        );
        assert!(!r.content.contains(".club.new"), "{}", r.content);
    }
    assert_eq!(
        std::fs::read_to_string(s.root.join("adapters/club/adapter.lua")).unwrap(),
        thumbs_script::tidy(good)
    );

    let r = s
        .call("adapter_test", json!({"adapter": "club", "tool": "me"}))
        .await;
    assert!(r.ok, "{}", r.content);
    assert!(r.content.starts_with("ok on fixtures:"), "{}", r.content);
    assert!(
        r.content.contains("\"name\": \"Sam\"")
            && r.content
                .contains("http: GET app.example.com/api/me -> 200"),
        "{}",
        r.content
    );

    let r = s.call("capture_read", json!({"capture": "club"})).await;
    assert!(
        r.content.starts_with(
            "club: 1 exchanges, page 1 of 1\n\n#1 GET https://app.example.com/api/me -> 200"
        ),
        "{}",
        r.content
    );
}
