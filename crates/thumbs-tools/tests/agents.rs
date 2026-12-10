//! Subagents through the real tools on a real node: budgets end them,
//! their parent stops them, and closing a parent closes its children.  The
//! model is scripted per session, by the first thing each session was told.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{
    ChatRequest, ChatResponse, Host, Model, ModelFactory, Node, NodeOptions, Role, SessionConfig,
    Tool, ToolCall, ToolCx, ToolResult, Usage,
};
use thumbs_proto::{Event, EventKind, ToolSpec};

enum Reply {
    Text(&'static str),
    Call(&'static str, Value),
    Slow(Duration, Box<Reply>),
}

/// Answers each session from its own script, picked by a word in the
/// session's first user message.
#[derive(Default)]
struct Scripts {
    by_word: Mutex<HashMap<&'static str, VecDeque<Reply>>>,
    seen: Mutex<Vec<ChatRequest>>,
}

impl Scripts {
    fn add(&self, word: &'static str, replies: Vec<Reply>) {
        self.by_word.lock().unwrap().insert(word, replies.into());
    }
    fn saw(&self, text: &str) -> bool {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.messages.iter().any(|m| m.content.contains(text)))
    }
}

#[async_trait]
impl Model for Scripts {
    fn name(&self) -> String {
        "fake".into()
    }
    async fn complete(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse> {
        self.seen.lock().unwrap().push(req.clone());
        let first = req
            .messages
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let mut reply = {
            let mut all = self.by_word.lock().unwrap();
            let key = *all
                .keys()
                .find(|w| first.contains(**w))
                .expect("a script for every session");
            all.get_mut(key)
                .unwrap()
                .pop_front()
                .unwrap_or(Reply::Text("(script ran out)"))
        };
        while let Reply::Slow(d, inner) = reply {
            tokio::time::sleep(d).await;
            reply = *inner;
        }
        let (text, tool_calls) = match reply {
            Reply::Text(t) => (t.to_string(), vec![]),
            Reply::Call(name, args) => (
                String::new(),
                vec![ToolCall {
                    id: "c0".into(),
                    name: name.into(),
                    arguments: args.to_string(),
                }],
            ),
            Reply::Slow(..) => unreachable!(),
        };
        if !text.is_empty() {
            on_delta(&text);
        }
        Ok(ChatResponse {
            text,
            tool_calls,
            usage: Usage {
                prompt: 100,
                completion: 10,
                cached: 0,
            },
            finish: "stop".into(),
            ttft_ms: 1,
            reasoning: String::new(),
        })
    }
}

/// Waits as long as it's told, so a stop can land mid-call.
struct Wait;

#[async_trait]
impl Tool for Wait {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "wait".into(),
            description: "waits".into(),
            input_schema: json!({"type": "object"}),
            version: 1,
            source: "builtin".into(),
            domains: vec![],
            chest: None,
            keywords: String::new(),
        }
    }
    async fn call(&self, _cx: ToolCx, input: Value) -> ToolResult {
        tokio::time::sleep(Duration::from_millis(input["ms"].as_u64().unwrap_or(0))).await;
        ToolResult::ok("waited")
    }
}

fn node(scripts: Arc<Scripts>) -> (Arc<Node>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let factory: ModelFactory = Arc::new(move |_| Ok(scripts.clone() as Arc<dyn Model>));
    let mut defaults = SessionConfig::default();
    defaults.model.model = "fake".into();
    let node = Node::new(NodeOptions {
        trace_dir: dir.path().join("traces"),
        defaults,
        cwd: dir.path().to_path_buf(),
        model_factory: factory,
        main_session: false,
    });
    for t in thumbs_tools::agent_tools() {
        node.register(t);
    }
    node.register(Arc::new(Wait));
    (node, dir)
}

/// A session's events from the node, or from its trace once it's closed.
fn events(node: &Node, session: &str) -> Vec<Event> {
    node.events(session).unwrap_or_else(|_| {
        let path = node.trace_dir().join(format!("{session}.jsonl"));
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    })
}

async fn wait_for(
    node: &Node,
    session: &str,
    what: &str,
    pred: impl Fn(&[Event]) -> bool,
) -> Vec<Event> {
    for _ in 0..500 {
        let events = events(node, session);
        if pred(&events) {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "timed out waiting for {what} in {session}: {:#?}",
        events(node, session)
    );
}

fn closed(events: &[Event]) -> Option<String> {
    events.iter().find_map(|e| match &e.kind {
        EventKind::SessionClosed { reason } => Some(reason.clone()),
        _ => None,
    })
}

fn live(node: &Node) -> Vec<String> {
    node.sessions().into_iter().map(|s| s.id).collect()
}

fn spawn(name: &str, task: &str, budget: Value) -> Reply {
    Reply::Call(
        "agent_spawn",
        json!({"name": name, "task": task, "budget": budget}),
    )
}

#[tokio::test]
async fn a_one_turn_child_replies_and_is_gone() {
    let m = Arc::new(Scripts::default());
    m.add(
        "BOSS",
        vec![
            spawn("helper", "HELPER: say hi", json!({"turns": 1})),
            Reply::Text("waiting"),
            Reply::Text("thanks"),
        ],
    );
    m.add("HELPER", vec![Reply::Text("hi from helper")]);
    let (node, _d) = node(m.clone());
    let boss = node.open_session(Some("boss".into()), None, None).unwrap();
    node.run_turn(&boss, "BOSS: get help").await.unwrap();
    let events = wait_for(&node, "helper", "the helper closing", |e| {
        closed(e).is_some()
    })
    .await;
    assert_eq!(closed(&events).as_deref(), Some("budget: turns"));
    assert!(
        !live(&node).contains(&"helper".to_string()),
        "{:?}",
        live(&node)
    );
    wait_for(&node, "boss", "the reply", |e| {
        e.iter().any(|e| matches!(&e.kind, EventKind::InboxReceived { text, .. } if text == "hi from helper"))
    })
    .await;
    for _ in 0..200 {
        if m.saw("[from agent:helper] hi from helper") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        m.saw("[from agent:helper] hi from helper"),
        "the parent's model read the reply"
    );
}

#[tokio::test]
async fn running_out_of_steps_or_time_ends_the_turn_and_the_child() {
    let m = Arc::new(Scripts::default());
    m.add(
        "BOSS",
        vec![
            spawn("busy", "BUSY: loop", json!({"steps": 2})),
            spawn("slow", "SLOW: wait", json!({"minutes": 0.003})),
            Reply::Text("waiting"),
        ],
    );
    m.add(
        "BUSY",
        (0..5)
            .map(|_| Reply::Call("wait", json!({"ms": 1})))
            .collect(),
    );
    m.add("SLOW", vec![Reply::Call("wait", json!({"ms": 10_000}))]);
    let (node, _d) = node(m.clone());
    let boss = node.open_session(Some("boss".into()), None, None).unwrap();
    node.run_turn(&boss, "BOSS: start them").await.unwrap();

    let busy = wait_for(&node, "busy", "busy closing", |e| closed(e).is_some()).await;
    assert_eq!(closed(&busy).as_deref(), Some("budget: steps"));
    let calls = busy
        .iter()
        .filter(|e| matches!(e.kind, EventKind::ModelCalled { .. }))
        .count();
    assert_eq!(calls, 2, "two model calls and no more");

    let slow = wait_for(&node, "slow", "slow closing", |e| closed(e).is_some()).await;
    assert_eq!(closed(&slow).as_deref(), Some("budget: minutes"));
    assert!(
        slow.iter().any(|e| matches!(&e.kind, EventKind::TurnEnded { reason, .. } if reason == "budget: minutes")),
        "the timer cut off the 10s call"
    );

    let boss_events = wait_for(&node, "boss", "both endings", |e| {
        let has = |t: &str| {
            e.iter().any(
                |e| matches!(&e.kind, EventKind::InboxReceived { text, .. } if text.contains(t)),
            )
        };
        has("budget: steps") && has("budget: minutes")
    })
    .await;
    assert!(!boss_events.is_empty());
    assert_eq!(live(&node), ["boss"]);
}

#[tokio::test]
async fn a_parent_stops_its_child_mid_call_and_no_one_else_can() {
    let m = Arc::new(Scripts::default());
    m.add(
        "BOSS",
        vec![
            spawn("worker", "WORKER: wait", json!({})),
            Reply::Slow(
                Duration::from_millis(150),
                Box::new(Reply::Call("agent_stop", json!({"name": "worker"}))),
            ),
            Reply::Text("stopped it"),
        ],
    );
    m.add(
        "WORKER",
        vec![
            Reply::Call("wait", json!({"ms": 10_000})),
            Reply::Text("never"),
        ],
    );
    m.add("OTHER", vec![]);
    let (node, _d) = node(m.clone());
    let boss = node.open_session(Some("boss".into()), None, None).unwrap();
    let other = node.open_session(Some("other".into()), None, None).unwrap();

    let refused = node.stop_agent(&other, "worker").await;
    assert!(refused.is_err(), "no worker yet");
    let started = std::time::Instant::now();
    node.run_turn(&boss, "BOSS: start and stop").await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));

    let worker = wait_for(&node, "worker", "the stop", |e| closed(e).is_some()).await;
    assert_eq!(closed(&worker).as_deref(), Some("stopped by its parent"));
    assert!(
        worker
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolCalled { .. }))
    );
    assert!(
        !worker.iter().any(|e| matches!(&e.kind, EventKind::ToolReturned { preview, .. } if preview.contains("waited"))),
        "stopped mid-call: {worker:#?}"
    );
    let boss_events = events(&node, &boss);
    assert!(
        boss_events.iter().any(|e| matches!(&e.kind, EventKind::ToolReturned { preview, .. } if preview.starts_with("Stopped and closed worker"))),
        "{boss_events:#?}"
    );
    assert!(
        !m.saw("[from agent:worker]"),
        "a stopped child sends nothing"
    );
    assert!(!live(&node).contains(&"worker".to_string()));
}

#[tokio::test]
async fn closing_a_parent_closes_its_children_and_refuses_strangers() {
    let m = Arc::new(Scripts::default());
    m.add(
        "BOSS",
        vec![spawn("kid", "KID: wait", json!({})), Reply::Text("ok")],
    );
    m.add("KID", vec![Reply::Call("wait", json!({"ms": 10_000}))]);
    m.add("OTHER", vec![]);
    let (node, _d) = node(m.clone());
    let boss = node.open_session(Some("boss".into()), None, None).unwrap();
    let other = node.open_session(Some("other".into()), None, None).unwrap();
    node.run_turn(&boss, "BOSS: start a kid").await.unwrap();
    wait_for(&node, "kid", "the kid working", |e| {
        e.iter()
            .any(|e| matches!(e.kind, EventKind::ToolCalled { .. }))
    })
    .await;

    let e = node
        .stop_agent(&other, "kid")
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("isn't a running subagent you started"), "{e}");
    assert!(live(&node).contains(&"kid".to_string()));

    assert!(node.close_session(&boss, "done"));
    let kid = wait_for(&node, "kid", "the kid closing", |e| closed(e).is_some()).await;
    assert_eq!(closed(&kid).as_deref(), Some("its parent closed"));
    assert_eq!(live(&node), ["other"]);
    assert!(
        !node.close_session(&boss, "again"),
        "closing twice is a no-op"
    );
}

#[tokio::test]
async fn a_bad_budget_is_refused() {
    let m = Arc::new(Scripts::default());
    m.add("BOSS", vec![]);
    let (node, _d) = node(m);
    let boss = node.open_session(Some("boss".into()), None, None).unwrap();
    let cx = ToolCx {
        session: boss,
        cwd: "/tmp".into(),
        call_seq: 0,
        host: node.clone(),
        cancel: Default::default(),
    };
    for (budget, why) in [
        (json!({"steps": 0}), "above 0"),
        (json!({"hours": 1}), "not hours"),
        (json!(3), "must be an object"),
    ] {
        let r = thumbs_tools::AgentSpawn
            .call(
                cx.clone(),
                json!({"name": "x", "task": "t", "budget": budget}),
            )
            .await;
        assert!(!r.ok && r.content.contains(why), "{budget}: {}", r.content);
    }
}
