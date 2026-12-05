//! The node and its loop against a scripted fake model, no network.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{
    ChatRequest, ChatResponse, Model, ModelFactory, Node, NodeOptions, Role, SessionConfig, Tool,
    ToolCall, ToolCx, ToolResult, Usage,
};
use thumbs_proto::{ClientMsg, Event, EventKind, ServerMsg, ToolSource, ToolSpec};

enum Reply {
    Text(&'static str),
    Calls(Vec<(&'static str, String)>),
    Slow(Duration, Box<Reply>),
}

struct FakeModel {
    name: String,
    script: Mutex<VecDeque<Reply>>,
    seen: Mutex<Vec<ChatRequest>>,
}

impl FakeModel {
    fn new(name: &str, script: Vec<Reply>) -> Arc<FakeModel> {
        Arc::new(FakeModel {
            name: name.into(),
            script: Mutex::new(script.into()),
            seen: Mutex::new(vec![]),
        })
    }
    fn requests(&self) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl Model for FakeModel {
    fn name(&self) -> String {
        self.name.clone()
    }
    async fn complete(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse> {
        self.seen.lock().unwrap().push(req.clone());
        let mut reply = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Reply::Text("(script ran out)"));
        while let Reply::Slow(d, inner) = reply {
            tokio::time::sleep(d).await;
            reply = *inner;
        }
        let usage = Usage {
            prompt: 100,
            completion: 10,
            cached: 60,
        };
        let (text, tool_calls) = match reply {
            Reply::Text(t) => (t.to_string(), vec![]),
            Reply::Calls(calls) => (
                String::new(),
                calls
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, arguments))| ToolCall {
                        id: format!("c{i}"),
                        name: name.into(),
                        arguments,
                    })
                    .collect(),
            ),
            Reply::Slow(..) => unreachable!(),
        };
        if !text.is_empty() {
            on_delta(&text);
        }
        Ok(ChatResponse {
            text,
            tool_calls,
            usage,
            finish: "stop".into(),
            ttft_ms: 1,
        })
    }
}

fn spec(name: &str, description: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type": "object"}),
        version: 1,
        source: "builtin".into(),
        domains: vec![],
        chest: None,
    }
}

/// Echoes its input, after an optional delay.
struct Echo {
    spec: ToolSpec,
    delay: Duration,
}

#[async_trait]
impl Tool for Echo {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }
    async fn call(&self, _cx: ToolCx, input: Value) -> ToolResult {
        tokio::time::sleep(self.delay).await;
        ToolResult::ok(format!("echo {input}"))
    }
}

fn echo(name: &str, description: &str) -> Arc<dyn Tool> {
    Arc::new(Echo {
        spec: spec(name, description),
        delay: Duration::ZERO,
    })
}

/// Calls `echo` through the host, so the nested call is traced as its child.
struct Nest;

#[async_trait]
impl Tool for Nest {
    fn spec(&self) -> ToolSpec {
        spec("nest", "calls echo")
    }
    async fn call(&self, cx: ToolCx, _input: Value) -> ToolResult {
        cx.invoke("echo", json!({"nested": true})).await
    }
}

struct Spawn;

#[async_trait]
impl Tool for Spawn {
    fn spec(&self) -> ToolSpec {
        spec("spawn", "starts a helper agent")
    }
    async fn call(&self, cx: ToolCx, _input: Value) -> ToolResult {
        let cfg = json!({"model": {"model": "child"}});
        match cx
            .host
            .spawn_agent(&cx.session, "helper", "say hi", Some(cfg))
            .await
        {
            Ok(id) => ToolResult::ok(format!("spawned {id}")),
            Err(e) => ToolResult::err(e.to_string()),
        }
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("thumbs-core-{name}-{}-{nanos}", std::process::id()))
}

fn node_with(
    name: &str,
    models: Vec<Arc<FakeModel>>,
    tools: Vec<Arc<dyn Tool>>,
) -> (Arc<Node>, PathBuf) {
    let trace_dir = temp_dir(name);
    let by_name: HashMap<String, Arc<FakeModel>> =
        models.iter().map(|m| (m.name.clone(), m.clone())).collect();
    let factory: ModelFactory = Arc::new(move |cfg| {
        let m = by_name
            .get(&cfg.model)
            .ok_or_else(|| anyhow::anyhow!("no fake model {}", cfg.model))?;
        Ok(m.clone() as Arc<dyn Model>)
    });
    let mut defaults = SessionConfig::default();
    defaults.model.model = models[0].name.clone();
    let cwd = temp_dir("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let node = Node::new(NodeOptions {
        trace_dir: trace_dir.clone(),
        defaults,
        cwd,
        model_factory: factory,
        main_session: true,
    });
    for t in tools {
        node.register(t);
    }
    (node, trace_dir)
}

async fn wait_for(
    node: &Node,
    session: &str,
    what: &str,
    pred: impl Fn(&[Event]) -> bool,
) -> Vec<Event> {
    for _ in 0..500 {
        let events = node.events(session).unwrap();
        if pred(&events) {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "timed out waiting for {what} in {session}: {:#?}",
        node.events(session).unwrap()
    );
}

fn kinds(events: &[Event]) -> Vec<&'static str> {
    events.iter().map(|e| e.kind.name()).collect()
}

fn tool_messages(req: &ChatRequest) -> Vec<String> {
    req.messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.clone())
        .collect()
}

#[tokio::test]
async fn a_turn_runs_tools_concurrently_and_reports_bad_json() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![
                ("echo", r#"{"text":"hi"}"#.into()),
                ("echo", "{not json".into()),
            ]),
            Reply::Text("all done"),
        ],
    );
    let (node, _) = node_with("turn", vec![model.clone()], vec![]);
    node.register(echo("echo", "echoes"));
    // main's tool list was fixed before echo existed, so open a fresh session.
    let s = node.open_session(Some("t1".into()), None, None).unwrap();
    let summary = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(summary.text, "all done");
    assert_eq!((summary.steps, summary.reason.as_str()), (2, "done"));
    assert_eq!(
        (summary.tokens_in, summary.tokens_out, summary.cached),
        (200, 20, 120)
    );

    let reqs = model.requests();
    assert_eq!(
        reqs[0]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["echo"]
    );
    let results = tool_messages(&reqs[1]);
    assert_eq!(results[0], r#"echo {"text":"hi"}"#);
    assert!(
        results[1].starts_with("error: the arguments for echo are not valid JSON"),
        "{}",
        results[1]
    );

    let events = node.events(&s).unwrap();
    let mc = events
        .iter()
        .find(|e| e.kind.name() == "model.called")
        .unwrap()
        .seq;
    let called: Vec<&Event> = events
        .iter()
        .filter(|e| e.kind.name() == "tool.called")
        .collect();
    assert_eq!(called.len(), 2);
    assert!(called.iter().all(|e| e.parent == Some(mc)));
    let k = kinds(&events);
    assert_eq!(k.first(), Some(&"session.opened"));
    assert!(
        k.ends_with(&["model.called", "message", "turn.ended"]),
        "{k:?}"
    );
}

#[tokio::test]
async fn tool_output_over_the_limit_is_truncated() {
    let model = FakeModel::new(
        "fake",
        vec![Reply::Calls(vec![(
            "echo",
            json!({"x": "a".repeat(100)}).to_string(),
        )])],
    );
    let (node, _) = node_with("trunc", vec![model.clone()], vec![echo("echo", "echoes")]);
    let s = node
        .open_session(None, None, Some(json!({"tool_output_limit": 20})))
        .unwrap();
    node.run_turn(&s, "go").await.unwrap();
    let out = &tool_messages(&model.requests()[1])[0];
    assert!(
        out.starts_with(
            "echo {\"x\":\"aaaaaaaaa\n[output truncated: showing the first 20 of 113 bytes]"
        ),
        "{out}"
    );
}

async fn collect_until_turn_end(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ServerMsg>,
) -> Vec<ServerMsg> {
    let mut out = vec![];
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let end = matches!(&m, ServerMsg::Event(e) if e.kind.name() == "turn.ended");
        out.push(m);
        if end {
            return out;
        }
    }
}

#[tokio::test]
async fn two_clients_see_identical_streams_and_filters_apply() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("echo", "{}".into())]),
            Reply::Text("hello"),
        ],
    );
    let (node, _) = node_with("two", vec![model], vec![echo("echo", "echoes")]);
    let s = node
        .open_session(Some("shared".into()), None, None)
        .unwrap();
    let (a_tx, mut a_rx) = node.connect();
    let (b_tx, mut b_rx) = node.connect();
    let (v_tx, mut v_rx) = node.connect();
    for (tx, filter) in [
        (&a_tx, None),
        (&b_tx, None),
        (
            &v_tx,
            Some(vec!["message".to_string(), "turn.ended".into()]),
        ),
    ] {
        tx.send(ClientMsg::Hello {
            client: "t".into(),
            filter,
        })
        .unwrap();
        tx.send(ClientMsg::Attach {
            session: s.clone(),
            from: 0,
        })
        .unwrap();
    }
    b_tx.send(ClientMsg::Say {
        session: s.clone(),
        text: "hi".into(),
    })
    .unwrap();
    let a = collect_until_turn_end(&mut a_rx).await;
    let b = collect_until_turn_end(&mut b_rx).await;
    assert!(matches!(a[0], ServerMsg::Welcome { .. }));
    assert_eq!(a, b);
    assert!(
        a.iter()
            .any(|m| matches!(m, ServerMsg::Event(e) if e.kind.name() == "text.delta"))
    );
    let v = collect_until_turn_end(&mut v_rx).await;
    let v_kinds: Vec<&str> = v
        .iter()
        .filter_map(|m| {
            if let ServerMsg::Event(e) = m {
                Some(e.kind.name())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(v_kinds, vec!["message", "turn.ended"]);
}

#[tokio::test]
async fn urgent_steer_cuts_off_a_slow_model_call() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Slow(Duration::from_secs(30), Box::new(Reply::Text("never"))),
            Reply::Text("replanned"),
        ],
    );
    let (node, _) = node_with("steer", vec![model.clone()], vec![]);
    node.say("main", "write a poem", "user").unwrap();
    for _ in 0..200 {
        if !model.requests().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    node.steer("main", "make it a haiku", "user", true).unwrap();
    let events = wait_for(&node, "main", "turn.ended", |e| {
        e.iter().any(|e| e.kind.name() == "turn.ended")
    })
    .await;
    let finishes: Vec<String> = events
        .iter()
        .filter_map(|e| {
            if let EventKind::ModelCalled { finish, .. } = &e.kind {
                Some(finish.clone())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(finishes, vec!["interrupted", "stop"]);
    let last = model.requests().pop().unwrap();
    let user = last
        .messages
        .iter()
        .rfind(|m| m.role == Role::User)
        .unwrap();
    assert!(user.content.contains("write a poem") && user.content.contains("make it a haiku"));
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::Message { text, .. } if text == "replanned"))
    );
}

#[tokio::test]
async fn cancel_stops_the_turn() {
    let model = FakeModel::new(
        "fake",
        vec![Reply::Slow(
            Duration::from_secs(30),
            Box::new(Reply::Text("never")),
        )],
    );
    let (node, _) = node_with("cancel", vec![model.clone()], vec![]);
    node.say("main", "go", "user").unwrap();
    wait_for(&node, "main", "turn.started", |e| {
        e.iter().any(|e| e.kind.name() == "turn.started")
    })
    .await;
    node.cancel("main").unwrap();
    let events = wait_for(&node, "main", "turn.ended", |e| {
        e.iter().any(|e| e.kind.name() == "turn.ended")
    })
    .await;
    assert!(
        matches!(&events.last().unwrap().kind, EventKind::TurnEnded { reason, .. } if reason == "cancelled")
    );
}

#[tokio::test]
async fn attach_replays_then_goes_live() {
    let model = FakeModel::new("fake", vec![Reply::Text("one"), Reply::Text("two")]);
    let (node, _) = node_with("attach", vec![model], vec![]);
    node.run_turn("main", "first").await.unwrap();
    let history = node.events("main").unwrap();
    let last = history.last().unwrap().seq;

    let (tx, mut rx) = node.connect();
    tx.send(ClientMsg::Attach {
        session: "main".into(),
        from: 0,
    })
    .unwrap();
    let mut replayed = vec![];
    let live_seq = loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            ServerMsg::Event(e) => replayed.push(e),
            ServerMsg::Live { seq, .. } => break seq,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(replayed, history);
    assert_eq!(live_seq, last);
    assert_eq!(
        replayed.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (1..=last).collect::<Vec<_>>()
    );

    tx.send(ClientMsg::Say {
        session: "main".into(),
        text: "second".into(),
    })
    .unwrap();
    let live = collect_until_turn_end(&mut rx).await;
    let ServerMsg::Event(first_live) = &live[0] else {
        panic!("{live:?}")
    };
    assert_eq!(first_live.seq, last + 1);
    assert!(matches!(&first_live.kind, EventKind::InboxReceived { text, .. } if text == "second"));

    let mut partial = node.subscribe("main", last - 1).unwrap();
    let ServerMsg::Event(e) = partial.recv().await.unwrap() else {
        panic!()
    };
    assert_eq!(e.seq, last - 1);
}

#[tokio::test]
async fn trace_lines_chain_back_to_the_inbox() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("nest", "{}".into())]),
            Reply::Calls(vec![("echo", "{}".into())]),
            Reply::Text("ok"),
        ],
    );
    let (node, trace_dir) = node_with(
        "trace",
        vec![model],
        vec![echo("echo", "echoes"), Arc::new(Nest)],
    );
    let s = node
        .open_session(Some("traced".into()), None, None)
        .unwrap();
    node.run_turn(&s, "go").await.unwrap();

    let text = std::fs::read_to_string(trace_dir.join("traced.jsonl")).unwrap();
    let events: Vec<Event> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events, node.events(&s).unwrap());
    assert_eq!(
        events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (1..=events.len() as u64).collect::<Vec<_>>()
    );
    let by_seq: HashMap<u64, &Event> = events.iter().map(|e| (e.seq, e)).collect();
    let returned: Vec<&Event> = events
        .iter()
        .filter(|e| e.kind.name() == "tool.returned")
        .collect();
    assert_eq!(returned.len(), 3, "nest, echo nested in nest, then echo");
    for r in returned {
        let mut e: &Event = r;
        while let Some(p) = e.parent {
            e = by_seq[&p];
        }
        assert_eq!(e.kind.name(), "inbox.received", "{r:?} roots at {e:?}");
    }
    let nested = events
        .iter()
        .find(|e| matches!(&e.kind, EventKind::ToolCalled { args, .. } if args.contains("nested")))
        .unwrap();
    assert!(
        matches!(&by_seq[&nested.parent.unwrap()].kind, EventKind::ToolCalled { tool, .. } if tool == "nest")
    );

    let EventKind::SessionOpened {
        prompt_hash,
        tools_hash,
        ..
    } = &events[0].kind
    else {
        panic!()
    };
    assert_eq!((prompt_hash.len(), tools_hash.len()), (64, 64));
    let EventKind::ModelCalled { req, .. } = &events
        .iter()
        .find(|e| e.kind.name() == "model.called")
        .unwrap()
        .kind
    else {
        panic!()
    };
    let blob: ChatRequest = serde_json::from_slice(&node.blob(req).unwrap()).unwrap();
    assert!(blob.messages[0].content.contains("coding agent"));
}

#[tokio::test]
async fn search_only_finds_and_calls_without_changing_the_tool_list() {
    let search = json!({"looking_for": "recent rides with elevation", "goal": "weekly summary", "domains": ["strava.com"]});
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("strava_rides", "{}".into())]),
            Reply::Calls(vec![("tool_search", search.to_string())]),
            Reply::Calls(vec![(
                "tool_call",
                json!({"name": "strava_rides", "input": {"n": 3}}).to_string(),
            )]),
            Reply::Text("you rode 3 times"),
            Reply::Calls(vec![(
                "tool_call",
                json!({"name": "strava_rides", "input": {}}).to_string(),
            )]),
            Reply::Text("ok"),
        ],
    );
    let mut rides = spec(
        "strava_rides",
        "List recent rides with distance and elevation",
    );
    rides.domains = vec!["strava.com".into()];
    let tools: Vec<Arc<dyn Tool>> = vec![
        echo("read", "Read a file"),
        echo("bash", "Run a shell command"),
        Arc::new(Echo {
            spec: rides,
            delay: Duration::ZERO,
        }),
    ];
    let (node, _) = node_with("search", vec![model.clone()], tools);
    let s = node
        .open_session(None, None, Some(json!({"tools": {"start": "search"}})))
        .unwrap();
    let summary = node.run_turn(&s, "summarize my week").await.unwrap();
    assert_eq!(summary.text, "you rode 3 times");

    let reqs = model.requests();
    for r in &reqs {
        assert_eq!(
            r.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["tool_search", "tool_call"]
        );
    }
    let results = tool_messages(&reqs[3]);
    assert!(
        results[0].contains("isn't in your tool list"),
        "{}",
        results[0]
    );
    assert!(
        results[1].contains("## strava_rides") && results[1].contains("input schema"),
        "{}",
        results[1]
    );
    assert_eq!(results[2], r#"echo {"n":3}"#);

    let events = node.events(&s).unwrap();
    let searched = events.iter().find_map(|e| match &e.kind {
        EventKind::ToolSearched {
            found, searcher, ..
        } => Some((found.clone(), searcher.clone())),
        _ => None,
    });
    assert_eq!(
        searched,
        Some((vec!["strava_rides".to_string()], "lexical".to_string()))
    );
    let inner = events
        .iter()
        .rfind(|e| matches!(&e.kind, EventKind::ToolCalled { tool, .. } if tool == "strava_rides"))
        .unwrap();
    let outer = events
        .iter()
        .find(|e| e.seq == inner.parent.unwrap())
        .unwrap();
    assert!(matches!(&outer.kind, EventKind::ToolCalled { tool, .. } if tool == "tool_call"));

    node.run_turn(&s, "again").await.unwrap();
    let again = tool_messages(model.requests().last().unwrap());
    assert!(
        again
            .last()
            .unwrap()
            .contains("hasn't been found this turn"),
        "{again:?}"
    );
}

#[tokio::test]
async fn a_subagent_reply_reaches_the_parent_inbox() {
    let parent = FakeModel::new(
        "parent",
        vec![
            Reply::Calls(vec![("spawn", "{}".into())]),
            Reply::Text("waiting"),
            Reply::Text("got it"),
        ],
    );
    let child = FakeModel::new("child", vec![Reply::Text("hi from child")]);
    let (node, _) = node_with("agent", vec![parent.clone(), child.clone()], vec![]);
    node.register(Arc::new(Spawn));
    let s = node.open_session(Some("boss".into()), None, None).unwrap();
    node.run_turn(&s, "get help").await.unwrap();
    let events = wait_for(&node, &s, "the agent's reply", |e| {
        e.iter().any(|e| matches!(&e.kind,
            EventKind::InboxReceived { from, text, .. } if from == "agent:helper" && text == "hi from child"))
    })
    .await;
    assert!(events.iter().any(
        |e| matches!(&e.kind, EventKind::AgentSpawned { session, .. } if session == "helper")
    ));
    // The reply lands mid-turn or starts a new one; either way the model reads it.
    for _ in 0..200 {
        let seen = parent.requests().iter().any(|r| {
            r.messages.iter().any(|m| {
                m.role == Role::User && m.content.contains("[from agent:helper] hi from child")
            })
        });
        if seen {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(parent.requests().iter().any(|r| {
        r.messages
            .iter()
            .any(|m| m.content.contains("[from agent:helper]"))
    }));
    let task = &child.requests()[0].messages[1];
    assert_eq!(task.content, "[from agent:boss] say hi");
    let info = node
        .sessions()
        .into_iter()
        .find(|i| i.id == "helper")
        .unwrap();
    assert_eq!(info.parent.as_deref(), Some("boss"));
}

#[tokio::test]
async fn a_slow_tool_becomes_a_job() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("slow", r#"{"q":1}"#.into())]),
            Reply::Text("started it"),
            Reply::Text("noted"),
        ],
    );
    let slow = Arc::new(Echo {
        spec: spec("slow", "takes a while"),
        delay: Duration::from_millis(300),
    });
    let (node, _) = node_with("job", vec![model.clone()], vec![slow]);
    let s = node
        .open_session(None, None, Some(json!({"job_after_ms": 30})))
        .unwrap();
    let summary = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(summary.text, "started it");
    assert!(
        tool_messages(&model.requests()[1])[0].starts_with("started job j1: slow is still running")
    );
    let events = wait_for(&node, &s, "the job's turn", |e| {
        e.iter().filter(|e| e.kind.name() == "turn.ended").count() == 2
    })
    .await;
    let finished = events
        .iter()
        .find(|e| e.kind.name() == "job.finished")
        .unwrap();
    let started = events
        .iter()
        .find(|e| e.kind.name() == "job.started")
        .unwrap();
    assert_eq!(finished.parent, Some(started.seq));
    let inbox = events
        .iter()
        .find(|e| matches!(&e.kind, EventKind::InboxReceived { from, .. } if from == "job:j1"))
        .unwrap();
    assert_eq!(inbox.parent, Some(finished.seq));
    let last = model.requests().pop().unwrap();
    assert!(
        last.messages
            .last()
            .unwrap()
            .content
            .contains(r#"echo {"q":1}"#)
    );
}

#[tokio::test]
async fn tools_put_runs_a_command_and_announces_the_change() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("upper", r#"{"a":1}"#.into())]),
            Reply::Text("ok"),
        ],
    );
    let (node, _) = node_with("put", vec![model.clone()], vec![]);
    let (tx, mut rx) = node.connect();
    let source = ToolSource::Command {
        command: "tr a-z A-Z".into(),
    };
    tx.send(ClientMsg::ToolsPut {
        spec: spec("upper", "uppercases its input"),
        source: source.clone(),
    })
    .unwrap();
    let ServerMsg::Tools { tools } = rx.recv().await.unwrap() else {
        panic!()
    };
    assert_eq!((tools[0].name.as_str(), tools[0].version), ("upper", 1));
    tx.send(ClientMsg::ToolsPut {
        spec: spec("upper", "uppercases its input"),
        source,
    })
    .unwrap();
    let ServerMsg::Tools { tools } = rx.recv().await.unwrap() else {
        panic!()
    };
    assert_eq!(tools[0].version, 2);
    let changes: Vec<(String, u32)> = node
        .events("main")
        .unwrap()
        .into_iter()
        .filter_map(|e| {
            if let EventKind::ToolsChanged {
                change, version, ..
            } = e.kind
            {
                Some((change, version))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        changes,
        vec![("added".to_string(), 1), ("replaced".to_string(), 2)]
    );

    let s = node.open_session(None, None, None).unwrap();
    node.run_turn(&s, "shout").await.unwrap();
    assert_eq!(tool_messages(&model.requests()[1])[0].trim(), r#"{"A":1}"#);

    tx.send(ClientMsg::ToolsDrop {
        name: "nope".into(),
    })
    .unwrap();
    assert!(matches!(rx.recv().await.unwrap(), ServerMsg::Error { .. }));
}

fn fixed_node(trace_dir: &std::path::Path, model: Arc<FakeModel>, main_session: bool) -> Arc<Node> {
    let factory: ModelFactory = Arc::new(move |_| Ok(model.clone() as Arc<dyn Model>));
    let node = Node::new(NodeOptions {
        trace_dir: trace_dir.to_path_buf(),
        defaults: SessionConfig::default(),
        cwd: std::env::temp_dir(),
        model_factory: factory,
        main_session,
    });
    node.register(echo("echo", "echoes"));
    node
}

#[tokio::test]
async fn a_session_resumes_from_its_trace() {
    let dir = temp_dir("resume");
    let first = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("echo", r#"{"n":1}"#.into())]),
            Reply::Text("first done"),
        ],
    );
    let node = fixed_node(&dir, first, false);
    assert!(node.sessions().is_empty(), "no main without main_session");
    let s = node.open_session(Some("r1".into()), None, None).unwrap();
    node.run_turn(&s, "hi").await.unwrap();
    let before = node.events(&s).unwrap();
    drop(node);

    let second = FakeModel::new("fake", vec![Reply::Text("second done")]);
    let node = fixed_node(&dir, second.clone(), false);
    assert!(node.resume_session("nope", None, None).is_err());
    let s = node.resume_session("r1", None, None).unwrap();
    let done = node.run_turn(&s, "again").await.unwrap();
    assert_eq!(done.text, "second done");

    let req = &second.requests()[0];
    let roles: Vec<Role> = req.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            Role::System,
            Role::User,
            Role::Assistant,
            Role::Tool,
            Role::Assistant,
            Role::User
        ]
    );
    assert_eq!(req.messages[1].content, "hi");
    assert_eq!(req.messages[2].tool_calls[0].name, "echo");
    assert_eq!(req.messages[3].content, r#"echo {"n":1}"#);
    assert_eq!(req.messages[4].content, "first done");
    assert_eq!(req.messages[5].content, "again");

    let after = node.events(&s).unwrap();
    assert_eq!(after[..before.len()], before[..]);
    let seqs: Vec<u64> = after.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=after.len() as u64).collect::<Vec<_>>());
    let lines = std::fs::read_to_string(dir.join("r1.jsonl")).unwrap();
    assert_eq!(lines.lines().count(), after.len());
    assert_eq!(
        kinds(&after)
            .iter()
            .filter(|k| **k == "session.opened")
            .count(),
        1
    );
}

struct Fail;

#[async_trait]
impl Tool for Fail {
    fn spec(&self) -> ToolSpec {
        spec("fail", "always fails")
    }
    async fn call(&self, _cx: ToolCx, _input: Value) -> ToolResult {
        ToolResult::err("no luck")
    }
}

#[tokio::test]
async fn a_repeated_failing_call_is_called_out_then_ends_the_turn() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("fail", r#"{"a":1,"b":2}"#.into())]),
            Reply::Calls(vec![("fail", r#"{ "b": 2, "a": 1 }"#.into())]),
            Reply::Calls(vec![("fail", r#"{"a":3}"#.into())]),
            Reply::Calls(vec![("fail", r#"{"a":1,"b":2}"#.into())]),
            Reply::Calls(vec![("fail", r#"{"a":1,"b":2}"#.into())]),
            Reply::Text("a new turn starts clean"),
        ],
    );
    let (node, _) = node_with("repeat", vec![model.clone()], vec![]);
    node.register(Arc::new(Fail));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("stuck", 4));
    let results = tool_messages(&model.requests()[3]);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0], "error: no luck");
    assert!(results[1].contains("already failed"), "{}", results[1]);
    assert!(!results[2].contains("already failed"), "{}", results[2]);
    let turn = node.run_turn(&s, "again").await.unwrap();
    assert_eq!(turn.text, "a new turn starts clean");
    let last = tool_messages(&model.requests()[5]);
    assert_eq!(
        last.len(),
        5,
        "the stuck call's result stays in the conversation"
    );
    assert!(!last[4].contains("already failed"), "{}", last[4]);
}

/// Fails with a different message every time, like tests rerun after a fix.
#[derive(Default)]
struct Flaky(std::sync::atomic::AtomicU32);

#[async_trait]
impl Tool for Flaky {
    fn spec(&self) -> ToolSpec {
        spec("flaky", "fails differently each time")
    }
    async fn call(&self, _cx: ToolCx, _input: Value) -> ToolResult {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ToolResult::err(format!("{n} tests failed"))
    }
}

#[tokio::test]
async fn a_repeat_is_the_same_call_with_the_same_result() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("echo", r#"{"x":1}"#.into())]),
            Reply::Calls(vec![("echo", r#"{"x":1}"#.into())]),
            Reply::Calls(vec![("flaky", "{}".into())]),
            Reply::Calls(vec![("flaky", "{}".into())]),
            Reply::Calls(vec![("flaky", "{}".into())]),
            Reply::Text("done"),
        ],
    );
    let (node, _) = node_with("same", vec![model.clone()], vec![]);
    node.register(echo("echo", "echoes"));
    node.register(Arc::new(Flaky::default()));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    let results = tool_messages(&model.requests().last().unwrap().clone());
    assert_eq!(
        turn.reason, "done",
        "a changing result is never stuck: {results:?}"
    );
    let results = tool_messages(&model.requests()[5]);
    assert_eq!(results[0], r#"echo {"x":1}"#);
    assert!(results[1].starts_with("[Same result"), "{}", results[1]);
    assert!(
        results[2..].iter().all(|r| !r.contains("already failed")),
        "{results:?}"
    );
}

#[tokio::test]
async fn a_tool_failing_again_and_again_ends_the_turn() {
    let script = (0..7)
        .map(|_| Reply::Calls(vec![("flaky", "{}".into())]))
        .chain([Reply::Text("unreached")])
        .collect();
    let model = FakeModel::new("fake", script);
    let (node, _) = node_with("streak", vec![model.clone()], vec![]);
    node.register(Arc::new(Flaky::default()));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("stuck", 6));
    let results = tool_messages(&model.requests()[5]);
    assert!(!results[1].contains("in a row"), "{}", results[1]);
    assert!(
        results[2].contains("3 failed flaky calls in a row"),
        "{}",
        results[2]
    );
}

/// Pi's loop: no guard, no prefix.  Every result reaches the model as the
/// tool said it, and only `max_steps` ends the turn early.
#[tokio::test]
async fn with_the_guards_off_every_result_goes_back_plain() {
    let script = (0..4)
        .map(|_| Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]))
        .chain((0..7).map(|_| Reply::Calls(vec![("flaky", "{}".into())])))
        .chain((0..2).map(|_| Reply::Calls(vec![("echo", r#"{"x":1}"#.into())])))
        .chain([Reply::Text("done")])
        .collect();
    let model = FakeModel::new("fake", script);
    let (node, _) = node_with("noguards", vec![model.clone()], vec![]);
    node.register(Arc::new(Fail));
    node.register(Arc::new(Flaky::default()));
    node.register(echo("echo", "echoes"));
    let off = json!({
        "guards": {"repeats": false, "streak_note": 0, "stuck_after": 0, "streak_stuck": 0},
        "error_prefix": false
    });
    let s = node.open_session(None, None, Some(off)).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("done", 14));
    let results = tool_messages(model.requests().last().unwrap());
    assert_eq!(results[..4], ["no luck"; 4]);
    assert!(
        results[4..11]
            .iter()
            .enumerate()
            .all(|(i, r)| *r == format!("{i} tests failed")),
        "{results:?}"
    );
    assert_eq!(results[11..], [r#"echo {"x":1}"#; 2]);
}

#[tokio::test]
async fn each_guard_turns_off_alone() {
    let script = (0..4)
        .map(|_| Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]))
        .chain([Reply::Text("done")])
        .chain((0..4).map(|_| Reply::Calls(vec![("flaky", "{}".into())])))
        .chain([Reply::Text("done")])
        .collect();
    let model = FakeModel::new("fake", script);
    let (node, _) = node_with("oneguard", vec![model.clone()], vec![]);
    node.register(Arc::new(Fail));
    node.register(Arc::new(Flaky::default()));
    let cfg = json!({"guards": {"stuck_after": 0}});
    let s = node.open_session(None, None, Some(cfg)).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        turn.reason, "done",
        "no stuck stop, and the streak stop is at 6"
    );
    let results = tool_messages(&model.requests()[4]);
    assert_eq!(results[0], "error: no luck");
    assert!(results[1..].iter().all(|r| r.contains("already failed")));
    let cfg = json!({"guards": {"streak_note": 0}});
    let s = node.open_session(None, None, Some(cfg)).unwrap();
    node.run_turn(&s, "go").await.unwrap();
    let results = tool_messages(model.requests().last().unwrap());
    assert_eq!(results.len(), 4);
    assert!(
        results.iter().all(|r| !r.contains("in a row")),
        "{results:?}"
    );
}

#[tokio::test]
async fn tool_text_and_order_shape_what_the_model_reads() {
    let model = FakeModel::new("fake", vec![Reply::Text("a"), Reply::Text("b")]);
    let (node, _) = node_with("tooltext", vec![model.clone()], vec![]);
    for name in ["mid", "alpha", "zeta"] {
        node.register(echo(name, "its own words"));
    }
    let schema = json!({"type": "object", "properties": {"q": {"type": "string"}}});
    let cfg = json!({
        "tool_order": ["zeta", "alpha", "not-registered"],
        "tool_text": {"alpha": {"description": "new words", "input_schema": schema}}
    });
    let shaped = node.open_session(None, None, Some(cfg)).unwrap();
    node.run_turn(&shaped, "go").await.unwrap();
    let plain = node.open_session(None, None, None).unwrap();
    node.run_turn(&plain, "go").await.unwrap();
    let names = |r: &ChatRequest| r.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    let reqs = model.requests();
    assert_eq!(names(&reqs[0]), ["zeta", "alpha", "mid"]);
    assert_eq!(reqs[0].tools[1].description, "new words");
    assert_eq!(reqs[0].tools[1].input_schema, schema);
    assert_eq!(reqs[0].tools[2].description, "its own words");
    assert_eq!(names(&reqs[1]), ["alpha", "mid", "zeta"]);
    assert_eq!(reqs[1].tools[0].description, "its own words");
}

#[tokio::test]
async fn a_resumed_session_keeps_its_error_prefix_setting() {
    let dir = temp_dir("resume-plain");
    let first = FakeModel::new("fake", vec![Reply::Calls(vec![("fail", "{}".into())])]);
    let cfg = json!({"error_prefix": false, "max_steps": 1});
    let node = fixed_node(&dir, first, false);
    node.register(Arc::new(Fail));
    let s = node
        .open_session(Some("p1".into()), None, Some(cfg.clone()))
        .unwrap();
    assert_eq!(node.run_turn(&s, "hi").await.unwrap().reason, "max_steps");
    drop(node);
    let second = FakeModel::new("fake", vec![Reply::Text("ok")]);
    let node = fixed_node(&dir, second.clone(), false);
    node.register(Arc::new(Fail));
    let s = node.resume_session("p1", None, Some(cfg)).unwrap();
    node.run_turn(&s, "again").await.unwrap();
    assert_eq!(tool_messages(&second.requests()[0]), ["no luck"]);
}
