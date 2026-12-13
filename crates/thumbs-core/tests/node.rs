//! The node and its loop against a scripted fake model, no network.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{
    ChatRequest, ChatResponse, Effect, Model, ModelFactory, Node, NodeOptions, Role, SessionConfig,
    Tool, ToolCall, ToolCx, ToolResult, ToolWords, Usage,
};
use thumbs_proto::{ClientMsg, Event, EventKind, ServerMsg, ToolSource, ToolSpec};

enum Reply {
    Text(&'static str),
    Calls(Vec<(&'static str, String)>),
    Slow(Duration, Box<Reply>),
    /// The reply, with this reasoning before it.
    Think(&'static str, Box<Reply>),
    /// Text that ran into the output limit.
    Cut(&'static str),
    /// A stream that broke after it started.
    Broke,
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
        let mut reasoning = String::new();
        let mut finish = "stop";
        loop {
            reply = match reply {
                Reply::Slow(d, inner) => {
                    tokio::time::sleep(d).await;
                    *inner
                }
                Reply::Think(r, inner) => {
                    reasoning = r.into();
                    *inner
                }
                Reply::Cut(t) => {
                    finish = "length";
                    Reply::Text(t)
                }
                Reply::Broke => {
                    return Err(anyhow::Error::new(thumbs_core::StreamBroke(
                        "the stream broke mid-response".into(),
                    )));
                }
                r => break reply = r,
            };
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
            _ => unreachable!(),
        };
        if !text.is_empty() {
            on_delta(&text);
        }
        Ok(ChatResponse {
            text,
            tool_calls,
            usage,
            finish: finish.into(),
            ttft_ms: 1,
            reasoning,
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
        keywords: String::new(),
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

/// Asks a tier-two agent holding only `echo`, as a chest does.
struct Ask;

#[async_trait]
impl Tool for Ask {
    fn spec(&self) -> ToolSpec {
        spec("ask", "asks the echo agent")
    }
    async fn call(&self, cx: ToolCx, _input: Value) -> ToolResult {
        let cfg = json!({"model": {"model": "child"}, "tools": {"start": ["echo"]}});
        match cx
            .host
            .ask_agent(&cx.session, "chest_echo", "echo 7", Some(cfg))
            .await
        {
            Ok(reply) => ToolResult::ok(format!("answer: {reply}")),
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
    node_configured(name, models, tools, |_| {})
}

fn node_configured(
    name: &str,
    models: Vec<Arc<FakeModel>>,
    tools: Vec<Arc<dyn Tool>>,
    configure: impl FnOnce(&mut SessionConfig),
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
    configure(&mut defaults);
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
async fn pi_words_reach_calls_that_never_get_to_a_tool() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![
                ("echo", "{\"text\":\"a\nb\\q\"}".into()),
                ("echo", "[1]".into()),
                ("echo", "{nope".into()),
                ("grep", "{nope".into()),
            ]),
            Reply::Text("done"),
        ],
    );
    let (node, _) = node_configured("piwords", vec![model.clone()], vec![], |c| {
        c.builtins.text = ToolWords::Pi;
        c.error_prefix = false;
    });
    node.register(echo("echo", "echoes"));
    let s = node.open_session(Some("p1".into()), None, None).unwrap();
    node.run_turn(&s, "go").await.unwrap();
    let results = tool_messages(&model.requests()[1]);
    assert_eq!(results[0], r#"echo {"text":"a\nb\\q"}"#, "repaired and run");
    assert_eq!(
        results[1],
        "Invalid arguments for tool \"echo\": Tool arguments must be a JSON object\n\nReceived arguments:\n[1]"
    );
    assert!(
        results[2].starts_with("Invalid arguments for tool \"echo\": ")
            && results[2].ends_with("\n\nReceived arguments:\n{nope"),
        "{}",
        results[2]
    );
    assert_eq!(
        results[3], "Tool grep not found",
        "looked up before parsing"
    );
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
async fn a_broken_stream_is_asked_again_but_not_forever() {
    let model = FakeModel::new("fake", vec![Reply::Broke, Reply::Text("done")]);
    let (node, _) = node_with("broke-once", vec![model.clone()], vec![]);
    node.say("main", "go", "user").unwrap();
    let events = wait_for(&node, "main", "turn.ended", |e| {
        e.iter().any(|e| e.kind.name() == "turn.ended")
    })
    .await;
    assert!(
        matches!(&events.last().unwrap().kind, EventKind::TurnEnded { reason, .. } if reason == "done"),
        "{:?}",
        kinds(&events)
    );
    assert!(
        kinds(&events).contains(&"error"),
        "the break stays on record"
    );
    assert_eq!(model.requests().len(), 2);

    let model = FakeModel::new("fake", vec![Reply::Broke, Reply::Broke, Reply::Broke]);
    let (node, _) = node_with("broke-always", vec![model.clone()], vec![]);
    node.say("main", "go", "user").unwrap();
    let events = wait_for(&node, "main", "turn.ended", |e| {
        e.iter().any(|e| e.kind.name() == "turn.ended")
    })
    .await;
    assert!(
        matches!(&events.last().unwrap().kind, EventKind::TurnEnded { reason, .. } if reason == "error")
    );
    assert_eq!(model.requests().len(), 3);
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

/// A hidden tool is a subagent's: a session that doesn't start with it
/// can't list, find or call it, and one that does can.
#[tokio::test]
async fn a_hidden_tool_is_only_for_a_session_that_starts_with_it() {
    let search = json!({"looking_for": "map a site's API", "goal": "connect a site"});
    let call = json!({"name": "site_map", "input": {}}).to_string();
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("tool_search", search.to_string())]),
            Reply::Calls(vec![("tool_call", call)]),
            Reply::Text("handed over"),
            Reply::Calls(vec![("site_map", "{}".into())]),
            Reply::Text("mapped"),
        ],
    );
    let tools: Vec<Arc<dyn Tool>> = vec![
        echo("read", "Read a file"),
        echo("site_map", "Map a site's API from its code"),
    ];
    let (node, _) = node_configured("hide", vec![model.clone()], tools, |c| {
        c.tools.hide = Some(vec!["site_map".into()]);
    });
    let s = node
        .open_session(None, None, Some(json!({"tools": {"start": "search"}})))
        .unwrap();
    node.run_turn(&s, "connect a site").await.unwrap();
    let reqs = model.requests();
    assert!(
        !reqs[0].tools.iter().any(|t| t.name == "site_map"),
        "a hidden tool is listed"
    );
    let results = tool_messages(&reqs[2]);
    assert!(!results[0].contains("site_map"), "found: {}", results[0]);
    assert!(
        results[1].contains("is for a subagent"),
        "called: {}",
        results[1]
    );

    let sub = node
        .open_session(None, None, Some(json!({"tools": {"start": ["site_map"]}})))
        .unwrap();
    let summary = node.run_turn(&sub, "map it").await.unwrap();
    assert_eq!(summary.text, "mapped");
    let reqs = model.requests();
    assert!(reqs[3].tools.iter().any(|t| t.name == "site_map"));
    assert_eq!(tool_messages(&reqs[4])[0], "echo {}");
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
    tx.send(ClientMsg::ToolSource {
        name: "upper".into(),
    })
    .unwrap();
    assert_eq!(
        rx.recv().await.unwrap(),
        ServerMsg::ToolSource {
            name: "upper".into(),
            language: "sh".into(),
            source: Some("tr a-z A-Z".into()),
            runs: vec![],
        }
    );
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
    let s = node.open_session(None, None, Some(old_guards())).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("stuck: stuck_after", 4)
    );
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

/// The guards as they were before `stuck_after_fail` and `streak_idle_stuck`.
fn old_guards() -> Value {
    json!({"guards": {"stuck_after_fail": 0, "streak_idle_stuck": 0, "reply_on_stuck": false}})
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
    let s = node.open_session(None, None, Some(old_guards())).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("stuck: streak_stuck", 6)
    );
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
        "guards": {"repeats": false, "streak_note": 0, "stuck_after": 0, "streak_stuck": 0,
                   "stuck_after_fail": 0, "streak_idle_stuck": 0},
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
    let cfg = json!({"guards": {"stuck_after": 0, "stuck_after_fail": 0, "streak_idle_stuck": 0}});
    let s = node.open_session(None, None, Some(cfg)).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        turn.reason, "done",
        "no stuck stop, and the streak stop is at 6"
    );
    let results = tool_messages(&model.requests()[4]);
    assert_eq!(results[0], "error: no luck");
    assert!(results[1..].iter().all(|r| r.contains("already failed")));
    let cfg = json!({"guards": {"streak_note": 0, "streak_idle_stuck": 0}});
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

#[tokio::test]
async fn a_failed_call_repeated_after_its_warning_ends_the_turn_with_a_reply() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]),
            Reply::Calls(vec![("fail", r#"{ "a": 1 }"#.into())]),
            Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]),
            Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]),
        ],
    );
    let (node, _) = node_with("repeat2", vec![model.clone()], vec![]);
    node.register(Arc::new(Fail));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("stuck: stuck_after", 3)
    );
    let reqs = model.requests();
    assert!(tool_messages(&reqs[2])[1].contains("already failed"));
    assert_eq!(reqs.len(), 4, "one reply step after the stop");
    let asked = &reqs[3].messages.last().unwrap().content;
    assert!(asked.contains("Reply now"), "{asked}");
    assert_eq!(
        tool_messages(&reqs[3]).len(),
        3,
        "the reply step's calls never ran"
    );
}

#[tokio::test]
async fn a_stuck_turn_replies_with_what_it_has() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]),
            Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]),
            Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]),
            Reply::Text("half done: the tool is down"),
        ],
    );
    let (node, _) = node_with("wrap", vec![model.clone()], vec![]);
    node.register(Arc::new(Fail));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(turn.reason, "stuck: stuck_after");
    assert_eq!(turn.text, "half done: the tool is down");
    let off = json!({"guards": {"reply_on_stuck": false}});
    let model = FakeModel::new(
        "fake",
        (0..3)
            .map(|_| Reply::Calls(vec![("fail", "{}".into())]))
            .collect(),
    );
    let (node, _) = node_with("nowrap", vec![model.clone()], vec![]);
    node.register(Arc::new(Fail));
    let s = node.open_session(None, None, Some(off)).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), model.requests().len()),
        ("stuck: stuck_after", 3)
    );
}

/// A test run that hangs the same way, or a failure that comes back the
/// same, after a file changed is news, not a loop.
#[tokio::test]
async fn the_same_failure_after_a_change_is_not_stuck() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]),
            Reply::Calls(vec![("writer", "{}".into())]),
            Reply::Calls(vec![("fail", r#"{"a":1}"#.into())]),
            Reply::Calls(vec![("hang", "{}".into())]),
            Reply::Calls(vec![("writer", "{}".into())]),
            Reply::Calls(vec![("hang", "{}".into())]),
            Reply::Text("done"),
        ],
    );
    let (node, _) = node_with("changed", vec![model.clone()], vec![]);
    node.register(Arc::new(Fail));
    node.register(Arc::new(Writer));
    node.register(Arc::new(Hang));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("done", 7));
}

/// A command that timed out, the same way every time.
struct Hang;

#[async_trait]
impl Tool for Hang {
    fn spec(&self) -> ToolSpec {
        spec("hang", "runs tests that never finish")
    }
    async fn call(&self, _cx: ToolCx, _input: Value) -> ToolResult {
        ToolResult::err("Command timed out after 60 seconds").with(Effect::Ran)
    }
}

/// Writes something, so a streak of other failures isn't going nowhere.
struct Writer;

#[async_trait]
impl Tool for Writer {
    fn spec(&self) -> ToolSpec {
        spec("writer", "changes a file")
    }
    async fn call(&self, _cx: ToolCx, _input: Value) -> ToolResult {
        ToolResult::ok("wrote it").with(Effect::Changed)
    }
}

#[tokio::test]
async fn a_streak_with_nothing_changed_stops_sooner() {
    let idle = (0..5)
        .map(|_| Reply::Calls(vec![("flaky", "{}".into())]))
        .chain([Reply::Text("unreached")])
        .collect();
    let model = FakeModel::new("fake", idle);
    let (node, _) = node_with("idle", vec![model.clone()], vec![]);
    node.register(Arc::new(Flaky::default()));
    node.register(Arc::new(Writer));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("stuck: streak_idle_stuck", 4)
    );

    // A command may have changed a file as much as a write did.
    for between in ["writer", "tests"] {
        let flaky = || Reply::Calls(vec![("flaky", "{}".into())]);
        let moving = vec![
            flaky(),
            flaky(),
            Reply::Calls(vec![(between, "{}".into())]),
            flaky(),
            flaky(),
            flaky(),
            flaky(),
            Reply::Text("unreached"),
        ];
        let model = FakeModel::new("fake", moving);
        let (node, _) = node_with("moving", vec![model.clone()], vec![]);
        node.register(Arc::new(Flaky::default()));
        node.register(Arc::new(Writer));
        node.register(Arc::new(Tests::default()));
        let s = node.open_session(None, None, None).unwrap();
        let turn = node.run_turn(&s, "go").await.unwrap();
        assert_eq!(
            (turn.reason.as_str(), turn.steps),
            ("stuck: streak_stuck", 7),
            "{between} ran mid-streak, so only streak_stuck (6) stops it"
        );
    }
}

/// Four lookups sent at once with the same wrong option are one mistake:
/// the model sees the errors together and gets to fix them.
#[tokio::test]
async fn calls_made_side_by_side_are_one_try_in_a_streak() {
    let four = || Reply::Calls((0..4).map(|_| ("flaky", "{}".into())).collect());
    let model = FakeModel::new("fake", vec![four(), four(), Reply::Text("fixed it")]);
    let (node, _) = node_with("side", vec![model.clone()], vec![]);
    node.register(Arc::new(Flaky::default()));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.text.as_str()),
        ("done", "fixed it")
    );
}

/// A test run that fails differently each time: the command ran fine.
#[derive(Default)]
struct Tests(std::sync::atomic::AtomicU32);

#[async_trait]
impl Tool for Tests {
    fn spec(&self) -> ToolSpec {
        spec("tests", "runs the tests")
    }
    async fn call(&self, _cx: ToolCx, _input: Value) -> ToolResult {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ToolResult::err(format!("{n} failed\nCommand exited with code 1")).with(Effect::Ran)
    }
}

#[tokio::test]
async fn a_command_that_ran_is_not_a_failed_call() {
    let script = || {
        (0..7)
            .map(|_| Reply::Calls(vec![("tests", "{}".into())]))
            .chain([Reply::Text("done")])
            .collect()
    };
    let model = FakeModel::new("fake", script());
    let (node, _) = node_with("ran", vec![model.clone()], vec![]);
    node.register(Arc::new(Tests::default()));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("done", 8));
    let results = tool_messages(model.requests().last().unwrap());
    assert!(
        results.iter().all(|r| !r.contains("in a row")),
        "{results:?}"
    );

    let model = FakeModel::new("fake", script());
    let (node, _) = node_with("ran-old", vec![model.clone()], vec![]);
    node.register(Arc::new(Tests::default()));
    let cfg = json!({"guards": {"exit_code_streak": true}});
    let s = node.open_session(None, None, Some(cfg)).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("stuck: streak_stuck", 6),
        "each run might have changed a file, so the idle streak never fires"
    );
}

/// What each assistant turn's reasoning looked like in each request.
fn reasonings(model: &FakeModel) -> Vec<Vec<String>> {
    model
        .requests()
        .iter()
        .map(|r| {
            r.messages
                .iter()
                .filter(|m| m.role == Role::Assistant)
                .map(|m| m.reasoning.clone())
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn reasoning_goes_back_as_configured() {
    let script = || {
        vec![
            Reply::Think(
                "plan a",
                Box::new(Reply::Calls(vec![("echo", "{}".into())])),
            ),
            Reply::Think("plan b", Box::new(Reply::Text("first"))),
            Reply::Text("second"),
        ]
    };
    let mut seen = HashMap::new();
    for mode in ["drop", "turn", "keep"] {
        let model = FakeModel::new("fake", script());
        let (node, _) = node_with(mode, vec![model.clone()], vec![]);
        node.register(echo("echo", "echoes"));
        let s = node
            .open_session(None, None, Some(json!({"reasoning": mode})))
            .unwrap();
        node.run_turn(&s, "one").await.unwrap();
        node.run_turn(&s, "two").await.unwrap();
        let resp = node.events(&s).unwrap().iter().find_map(|e| match &e.kind {
            EventKind::ModelCalled { resp, .. } => Some(resp.clone()),
            _ => None,
        });
        let blob = String::from_utf8(node.blob(&resp.unwrap()).unwrap()).unwrap();
        assert!(
            blob.contains("plan a"),
            "the trace keeps it in every mode: {blob}"
        );
        seen.insert(mode, reasonings(&model));
    }
    let none = || vec![String::new(); 2];
    assert_eq!(seen["drop"][1], [""]);
    assert_eq!(seen["drop"][2], none());
    assert_eq!(seen["turn"][1], ["plan a"]);
    assert_eq!(seen["turn"][2], none(), "a new user message ends the turn");
    assert_eq!(seen["keep"][1], ["plan a"]);
    assert_eq!(seen["keep"][2], ["plan a", "plan b"]);
}

#[tokio::test]
async fn a_reply_cut_off_before_a_tool_call_gets_one_nudge() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Think("so long", Box::new(Reply::Cut(""))),
            Reply::Cut("still going"),
            Reply::Cut("ended"),
        ],
    );
    let (node, _) = node_with("length", vec![model.clone()], vec![]);
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("done", 2),
        "one nudge a turn"
    );
    assert_eq!(turn.text, "still going");
    let req = &model.requests()[1];
    let roles: Vec<Role> = req.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [Role::System, Role::User],
        "the empty cut-off turn is dropped"
    );
    assert!(
        req.messages[1]
            .content
            .starts_with("go\n\nYou used up the output limit"),
        "{}",
        req.messages[1].content
    );
    let events = node.events(&s).unwrap();
    assert!(events.iter().any(|e| matches!(&e.kind,
        EventKind::Message { role, from: Some(f), .. } if role == "user" && f == "thumbs")));

    let model = FakeModel::new("fake", vec![Reply::Cut("ended")]);
    let (node, _) = node_with("length-end", vec![model.clone()], vec![]);
    let s = node
        .open_session(None, None, Some(json!({"on_length": "end"})))
        .unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("done", 1));

    let model = FakeModel::new("fake", vec![Reply::Cut("a long answer, cut off")]);
    let (node, _) = node_with("length-text", vec![model.clone()], vec![]);
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("done", 1),
        "a reply with text is an answer, not a stall"
    );
}

/// Checks each request in a turn starts with the whole of the one before,
/// so the server's prompt cache covers it.  A user message can grow at its
/// end, where a later one merged into it, and still be cached up to there.
fn each_extends_the_last(reqs: &[ChatRequest]) {
    for (i, w) in reqs.windows(2).enumerate() {
        let n = w[0].messages.len();
        let why = format!("request {} isn't request {i} plus more", i + 1);
        assert_eq!(w[1].messages[..n - 1], w[0].messages[..n - 1], "{why}");
        let (was, now) = (&w[0].messages[n - 1], &w[1].messages[n - 1]);
        assert!(
            now.content.starts_with(&was.content)
                && (now.role, &now.reasoning) == (was.role, &was.reasoning),
            "{why}: {was:?} became {now:?}"
        );
    }
}

#[tokio::test]
async fn turn_keeps_the_turns_thinking_across_jobs_and_nudges() {
    let script = || {
        vec![
            Reply::Think("a", Box::new(Reply::Calls(vec![("slow", "{}".into())]))),
            Reply::Think(
                "b",
                Box::new(Reply::Slow(
                    Duration::from_millis(600),
                    Box::new(Reply::Calls(vec![("echo", "{}".into())])),
                )),
            ),
            Reply::Think("long", Box::new(Reply::Cut(""))),
            Reply::Think("c", Box::new(Reply::Calls(vec![("echo", "{}".into())]))),
            Reply::Text("done"),
            Reply::Text("next"),
        ]
    };
    for mode in ["turn", "keep"] {
        let slow = Arc::new(Echo {
            spec: spec("slow", "takes a while"),
            delay: Duration::from_millis(200),
        });
        let model = FakeModel::new("fake", script());
        let (node, _) = node_with(
            mode,
            vec![model.clone()],
            vec![slow, echo("echo", "echoes")],
        );
        let cfg = json!({"reasoning": mode, "job_after_ms": 30});
        let s = node.open_session(None, None, Some(cfg)).unwrap();
        let turn = node.run_turn(&s, "go").await.unwrap();
        assert_eq!((turn.reason.as_str(), turn.text.as_str()), ("done", "done"));
        node.run_turn(&s, "again").await.unwrap();
        let reqs = model.requests();
        assert!(
            reqs[2]
                .messages
                .iter()
                .any(|m| m.content.starts_with("[from job:j1]")),
            "the job lands mid-turn: {:?}",
            reqs[2].messages
        );
        assert!(
            reqs[3]
                .messages
                .last()
                .unwrap()
                .content
                .ends_with("or give your answer."),
            "{:?}",
            reqs[3].messages
        );
        let seen = reasonings(&model);
        assert_eq!(seen[2], ["a", "b"], "{mode}: a job's message keeps it");
        assert_eq!(seen[3], ["a", "b"], "{mode}: so does the nudge");
        assert_eq!(seen[4], ["a", "b", "c"], "{mode}");
        each_extends_the_last(&reqs[..5]);
        if mode == "turn" {
            assert_eq!(seen[5], ["", "", "", ""], "a new turn drops it");
        } else {
            assert_eq!(seen[5], ["a", "b", "c", ""]);
            each_extends_the_last(&reqs);
        }
    }
}

#[tokio::test]
async fn a_resumed_session_keeps_a_nudge_its_turn_ended_on() {
    let dir = temp_dir("resume-nudge");
    let cfg = json!({"max_steps": 1});
    let first = FakeModel::new(
        "fake",
        vec![Reply::Think("so long", Box::new(Reply::Cut("")))],
    );
    let node = fixed_node(&dir, first, false);
    let s = node
        .open_session(Some("n1".into()), None, Some(cfg.clone()))
        .unwrap();
    assert_eq!(node.run_turn(&s, "hi").await.unwrap().reason, "max_steps");
    drop(node);
    let second = FakeModel::new("fake", vec![Reply::Text("ok")]);
    let node = fixed_node(&dir, second.clone(), false);
    let s = node.resume_session("n1", None, Some(cfg)).unwrap();
    node.run_turn(&s, "again").await.unwrap();
    let req = &second.requests()[0];
    let roles: Vec<Role> = req.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [Role::System, Role::User],
        "the cut-off reply stays dropped"
    );
    assert!(
        req.messages[1]
            .content
            .starts_with("hi\n\nYou used up the output limit")
            && req.messages[1].content.ends_with("\n\nagain"),
        "{}",
        req.messages[1].content
    );
}

#[tokio::test]
async fn a_resumed_session_keeps_its_reasoning() {
    let dir = temp_dir("resume-think");
    let keep = json!({"reasoning": "keep"});
    let first = FakeModel::new(
        "fake",
        vec![Reply::Think("thought", Box::new(Reply::Text("said")))],
    );
    let node = fixed_node(&dir, first, false);
    let s = node
        .open_session(Some("k1".into()), None, Some(keep.clone()))
        .unwrap();
    node.run_turn(&s, "hi").await.unwrap();
    drop(node);
    let second = FakeModel::new("fake", vec![Reply::Text("ok")]);
    let node = fixed_node(&dir, second.clone(), false);
    let s = node.resume_session("k1", None, Some(keep)).unwrap();
    node.run_turn(&s, "again").await.unwrap();
    assert_eq!(reasonings(&second), [["thought"]]);
}

/// `write` as the stop rules see it: writes `content` to `path` in the
/// session's cwd, and fails without `content`.
struct FileWrite;

#[async_trait]
impl Tool for FileWrite {
    fn spec(&self) -> ToolSpec {
        spec("write", "writes a whole file")
    }
    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let (Some(path), Some(content)) = (input["path"].as_str(), input["content"].as_str())
        else {
            return ToolResult::err("write needs path and content");
        };
        match std::fs::write(cx.cwd.join(path), content) {
            Ok(()) => ToolResult::ok(format!("wrote {path}")).with(Effect::Changed),
            Err(e) => ToolResult::err(e.to_string()),
        }
    }
}

/// `edit` that never finds its oldText, saying so in words that change
/// with the input, so only the new rule (not a repeat guard) can stop it.
struct MissEdit;

#[async_trait]
impl Tool for MissEdit {
    fn spec(&self) -> ToolSpec {
        spec("edit", "edits a file")
    }
    async fn call(&self, _cx: ToolCx, input: Value) -> ToolResult {
        ToolResult::err(format!("oldText {} not found", input["oldText"]))
    }
}

fn write_call(path: &str, content: &str) -> Reply {
    let args = json!({"path": path, "content": content}).to_string();
    Reply::Calls(vec![("write", args)])
}

fn miss(n: u32) -> Reply {
    Reply::Calls(vec![("edit", json!({"oldText": n}).to_string())])
}

fn stop_node(name: &str, model: &Arc<FakeModel>, cfg: Value) -> (Arc<Node>, String, PathBuf) {
    let (node, _) = node_with(name, vec![model.clone()], vec![]);
    node.register(Arc::new(FileWrite));
    node.register(Arc::new(MissEdit));
    node.register(Arc::new(Breaker));
    node.register(echo("read", "reads"));
    node.register(Arc::new(Echo {
        spec: spec("slow", "takes a while"),
        delay: Duration::from_millis(500),
    }));
    let cwd = temp_dir(&format!("{name}-cwd"));
    std::fs::create_dir_all(&cwd).unwrap();
    let s = node
        .open_session(None, Some(cwd.clone()), Some(cfg))
        .unwrap();
    (node, s, cwd)
}

#[tokio::test]
async fn a_successful_write_ends_the_turn_when_asked() {
    let script = || {
        vec![
            Reply::Calls(vec![("write", json!({"path": "a.txt"}).to_string())]),
            write_call("a.txt", "done"),
            Reply::Text("I wrote a.txt"),
        ]
    };
    let model = FakeModel::new("fake", script());
    let cfg = json!({"end_after_write": true});
    let (node, s, cwd) = stop_node("after-write", &model, cfg);
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps, turn.text.as_str()),
        ("done: end_after_write", 2, ""),
        "a failed write doesn't end it, a good one does, with no summary call"
    );
    assert_eq!(model.requests().len(), 2);
    assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "done");
    let events = node.events(&s).unwrap();
    let ended = events.iter().rev().find_map(|e| match &e.kind {
        EventKind::TurnEnded { reason, .. } => Some(reason.clone()),
        _ => None,
    });
    assert_eq!(ended.as_deref(), Some("done: end_after_write"));

    let model = FakeModel::new("fake", script());
    let (node, s, _) = stop_node("after-write-off", &model, json!({}));
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("done", 3),
        "off by default"
    );
}

#[tokio::test]
async fn failed_edits_in_a_row_end_a_retry_turn_but_not_the_first() {
    let model = FakeModel::new(
        "fake",
        vec![
            miss(1),
            miss(2),
            miss(3),
            Reply::Text("first turn ends on its own"),
            miss(4),
            Reply::Calls(vec![("read", "{}".into())]),
            miss(5),
            miss(6),
            Reply::Text("unreached"),
        ],
    );
    let cfg = json!({"guards": {"retry_fail_stop": 2}});
    let (node, s, _) = stop_node("retry-fail", &model, cfg);
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("done", 4));
    let turn = node.run_turn(&s, "the tests still fail").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("stuck: retry_fail_stop", 4),
        "a read between two misses breaks the run"
    );

    let model = FakeModel::new(
        "fake",
        vec![
            miss(1),
            Reply::Text("ok"),
            miss(2),
            miss(3),
            Reply::Text("ok"),
        ],
    );
    let (node, s, _) = stop_node("retry-fail-off", &model, json!({}));
    node.run_turn(&s, "go").await.unwrap();
    let turn = node.run_turn(&s, "again").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("done", 3),
        "off by default"
    );
}

#[tokio::test]
async fn a_resumed_session_knows_its_next_turn_is_a_retry() {
    let dir = temp_dir("retry-resume");
    let cwd = temp_dir("retry-resume-cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let cfg = json!({"guards": {"retry_fail_stop": 2}});
    let open = |model: Arc<FakeModel>| {
        let node = fixed_node(&dir, model, false);
        node.register(Arc::new(MissEdit));
        node
    };
    let node = open(FakeModel::new(
        "fake",
        vec![miss(1), miss(2), Reply::Text("ok")],
    ));
    let s = node
        .open_session(Some("rr".into()), Some(cwd.clone()), Some(cfg.clone()))
        .unwrap();
    assert_eq!(node.run_turn(&s, "go").await.unwrap().reason, "done");
    drop(node);
    let node = open(FakeModel::new(
        "fake",
        vec![miss(3), miss(4), Reply::Text("no")],
    ));
    let s = node.resume_session("rr", None, Some(cfg)).unwrap();
    let turn = node.run_turn(&s, "again").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("stuck: retry_fail_stop", 2)
    );
}

fn verify_events(events: &[Event]) -> Vec<(String, Option<i32>, f64)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::VerifyRan {
                why, exit, score, ..
            } => Some((why.clone(), *exit, *score)),
            _ => None,
        })
        .collect()
}

fn restored(events: &[Event]) -> Vec<(Vec<String>, f64, f64)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::FilesRestored { files, score, from } => Some((files.clone(), *score, *from)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn verify_ends_the_turn_on_a_full_pass_and_the_model_never_sees_it() {
    let model = FakeModel::new(
        "fake",
        vec![
            write_call("out.txt", "nope"),
            write_call("out.txt", "PASS"),
            Reply::Text("unreached"),
        ],
    );
    let cfg = json!({"verify": {
        "command": "echo VERIFY-SAYS; grep -q PASS out.txt",
        "score": "exit"
    }});
    let (node, s, _) = stop_node("verify-pass", &model, cfg);
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("done: verify passed", 2)
    );
    let events = node.events(&s).unwrap();
    assert_eq!(
        verify_events(&events),
        [
            ("change".into(), Some(1), 0.0),
            ("change".into(), Some(0), 1.0)
        ],
        "no baseline when nothing reads it"
    );
    for req in model.requests() {
        let all = serde_json::to_string(&req).unwrap();
        assert!(!all.contains("VERIFY-SAYS"), "{all}");
    }
}

#[tokio::test]
async fn verify_stops_after_changes_that_dont_help_and_restores_the_best() {
    let model = FakeModel::new(
        "fake",
        vec![
            write_call("out.txt", "2 failed, 2 passed in 0.1s"),
            write_call("out.txt", "3 failed, 1 passed in 0.1s"),
            write_call("out.txt", "4 failed, 0 passed in 0.1s"),
            Reply::Text("unreached"),
        ],
    );
    let cfg = json!({"verify": {
        "command": "cat out.txt; exit 1",
        "stop_after_no_gain": 2,
        "restore_best": true
    }});
    let (node, s, cwd) = stop_node("verify-best", &model, cfg);
    std::fs::write(cwd.join("out.txt"), "3 failed, 1 passed in 0.1s").unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.steps),
        ("done: stop_after_no_gain", 3)
    );
    let events = node.events(&s).unwrap();
    let runs: Vec<(String, f64)> = verify_events(&events)
        .into_iter()
        .map(|(why, _, score)| (why, score))
        .collect();
    assert_eq!(
        runs,
        [
            ("start".into(), 0.25),
            ("change".into(), 0.5),
            ("change".into(), 0.25),
            ("change".into(), 0.0)
        ]
    );
    assert_eq!(restored(&events), [(vec!["out.txt".to_string()], 0.5, 0.0)]);
    assert_eq!(
        std::fs::read_to_string(cwd.join("out.txt")).unwrap(),
        "2 failed, 2 passed in 0.1s"
    );
    let kinds = kinds(&events);
    let n = kinds.len();
    assert_eq!(kinds[n - 2..], ["files.restored", "turn.ended"]);
}

#[tokio::test]
async fn a_turn_that_only_makes_things_worse_ends_where_it_began() {
    let model = FakeModel::new(
        "fake",
        vec![
            write_call("out.txt", "4 failed, 0 passed in 0.1s"),
            Reply::Calls(vec![("read", "{}".into())]),
            Reply::Text("done"),
        ],
    );
    let cfg = json!({"verify": {"command": "cat out.txt; exit 1", "restore_best": true}});
    let (node, s, cwd) = stop_node("verify-worse", &model, cfg);
    std::fs::write(cwd.join("out.txt"), "1 failed, 1 passed in 0.1s").unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(turn.reason, "done", "stop_after_no_gain = 0 never stops");
    let events = node.events(&s).unwrap();
    assert_eq!(restored(&events), [(vec!["out.txt".to_string()], 0.5, 0.0)]);
    assert_eq!(
        std::fs::read_to_string(cwd.join("out.txt")).unwrap(),
        "1 failed, 1 passed in 0.1s"
    );
}

/// A shell command that breaks the work, as a model's `sed -i` might.
struct Breaker;

#[async_trait]
impl Tool for Breaker {
    fn spec(&self) -> ToolSpec {
        spec("bash", "runs a command")
    }
    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let out = input["out"]
            .as_str()
            .unwrap_or("2 failed, 0 passed in 0.1s");
        std::fs::write(cx.cwd.join("out.txt"), out).unwrap();
        ToolResult::ok("ran").with(Effect::Ran)
    }
}

#[tokio::test]
async fn a_command_since_the_last_run_gets_the_files_scored_again_at_the_end() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("bash", "{}".into())]),
            Reply::Text("done"),
        ],
    );
    let cfg = json!({"verify": {"command": "cat out.txt; exit 1", "restore_best": true}});
    let (node, s, cwd) = stop_node("verify-stale", &model, cfg);
    std::fs::write(cwd.join("out.txt"), "1 failed, 1 passed in 0.1s").unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(turn.reason, "done");
    let events = node.events(&s).unwrap();
    let whys: Vec<String> = verify_events(&events).into_iter().map(|v| v.0).collect();
    assert_eq!(whys, ["start", "end"]);
    assert_eq!(restored(&events).len(), 1);
    assert_eq!(
        std::fs::read_to_string(cwd.join("out.txt")).unwrap(),
        "1 failed, 1 passed in 0.1s"
    );
}

#[tokio::test]
async fn a_write_beside_a_job_still_running_doesnt_end_the_turn() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![
                (
                    "write",
                    json!({"path": "a.txt", "content": "x"}).to_string(),
                ),
                ("slow", "{}".into()),
            ]),
            Reply::Text("waiting on the job"),
        ],
    );
    let cfg = json!({"end_after_write": true, "job_after_ms": 50});
    let (node, s, _) = stop_node("after-write-job", &model, cfg);
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("done", 2));
}

#[tokio::test]
async fn a_command_that_fixes_the_files_after_a_worse_change_isnt_undone() {
    let fixed = "0 failed, 4 passed in 0.1s";
    let model = FakeModel::new(
        "fake",
        vec![
            write_call("out.txt", "2 failed, 2 passed in 0.1s"),
            write_call("out.txt", "3 failed, 1 passed in 0.1s"),
            Reply::Calls(vec![("bash", json!({"out": fixed}).to_string())]),
            Reply::Text("done"),
        ],
    );
    let cfg = json!({"verify": {"command": "cat out.txt; exit 1", "restore_best": true}});
    let (node, s, cwd) = stop_node("verify-bash-fix", &model, cfg);
    std::fs::write(cwd.join("out.txt"), "3 failed, 1 passed in 0.1s").unwrap();
    assert_eq!(node.run_turn(&s, "go").await.unwrap().reason, "done");
    let events = node.events(&s).unwrap();
    let runs: Vec<(String, f64)> = verify_events(&events)
        .into_iter()
        .map(|(why, _, score)| (why, score))
        .collect();
    assert_eq!(
        runs,
        [
            ("start".into(), 0.25),
            ("change".into(), 0.5),
            ("change".into(), 0.25),
            ("end".into(), 1.0)
        ],
        "the end scores the files again even when the last run was below the best"
    );
    assert!(restored(&events).is_empty());
    assert_eq!(std::fs::read_to_string(cwd.join("out.txt")).unwrap(), fixed);
}

#[tokio::test]
async fn a_verify_run_that_times_out_scores_zero_and_the_best_comes_back() {
    let model = FakeModel::new(
        "fake",
        vec![write_call("out.txt", "hang"), Reply::Text("done")],
    );
    let cfg = json!({"verify": {
        "command": "grep -q hang out.txt && sleep 30; cat out.txt; exit 1",
        "timeout_secs": 1,
        "restore_best": true
    }});
    let (node, s, cwd) = stop_node("verify-timeout", &model, cfg);
    std::fs::write(cwd.join("out.txt"), "3 failed, 1 passed in 0.1s").unwrap();
    assert_eq!(node.run_turn(&s, "go").await.unwrap().reason, "done");
    let events = node.events(&s).unwrap();
    assert_eq!(
        verify_events(&events),
        [
            ("start".into(), Some(1), 0.25),
            ("change".into(), None, 0.0)
        ]
    );
    assert_eq!(
        restored(&events),
        [(vec!["out.txt".to_string()], 0.25, 0.0)]
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("out.txt")).unwrap(),
        "3 failed, 1 passed in 0.1s"
    );
}

/// A verify command that stalls on worse work while `hang` exists, after
/// saying so.
const STALLS: &str = "test -e hang && grep -q worse out.txt && { touch started; sleep 30; }; \
     cat out.txt; exit 1";

async fn started(cwd: &std::path::Path) {
    for _ in 0..1000 {
        if cwd.join("started").exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("verify never started");
}

#[tokio::test]
async fn an_urgent_steer_doesnt_wait_for_a_verify_run() {
    let model = FakeModel::new(
        "fake",
        vec![write_call("out.txt", "worse"), Reply::Text("steered")],
    );
    let cfg = json!({"verify": {"command": STALLS, "restore_best": true}});
    let (node, s, cwd) = stop_node("verify-steer", &model, cfg);
    std::fs::write(cwd.join("out.txt"), "1 failed, 1 passed in 0.1s").unwrap();
    std::fs::write(cwd.join("hang"), "").unwrap();
    let t0 = std::time::Instant::now();
    let turn = {
        let (node, s) = (node.clone(), s.clone());
        tokio::spawn(async move { node.run_turn(&s, "go").await.unwrap() })
    };
    started(&cwd).await;
    std::fs::remove_file(cwd.join("hang")).unwrap();
    node.steer(&s, "stop and look", "user", true).unwrap();
    let turn = turn.await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(20));
    assert_eq!((turn.reason.as_str(), turn.steps), ("done", 2));
    let last = model.requests().pop().unwrap();
    assert!(
        serde_json::to_string(&last)
            .unwrap()
            .contains("stop and look")
    );
    let events = node.events(&s).unwrap();
    let whys: Vec<(String, Option<i32>)> = verify_events(&events)
        .into_iter()
        .map(|(why, exit, _)| (why, exit))
        .collect();
    assert_eq!(
        whys,
        [
            ("start".into(), Some(1)),
            ("change".into(), None),
            ("end".into(), Some(1))
        ],
        "a stopped run leaves the files unscored, so the end scores them"
    );
    assert_eq!(restored(&events).len(), 1);
}

#[tokio::test]
async fn a_cancel_during_verify_ends_the_turn_cancelled_and_leaves_the_files() {
    let model = FakeModel::new(
        "fake",
        vec![write_call("out.txt", "worse"), Reply::Text("unreached")],
    );
    let cfg = json!({"end_after_write": true, "verify": {"command": STALLS, "restore_best": true}});
    let (node, s, cwd) = stop_node("verify-cancel", &model, cfg);
    std::fs::write(cwd.join("out.txt"), "1 failed, 1 passed in 0.1s").unwrap();
    std::fs::write(cwd.join("hang"), "").unwrap();
    let turn = {
        let (node, s) = (node.clone(), s.clone());
        tokio::spawn(async move { node.run_turn(&s, "go").await.unwrap() })
    };
    started(&cwd).await;
    node.cancel(&s).unwrap();
    let turn = turn.await.unwrap();
    assert_eq!((turn.reason.as_str(), turn.steps), ("cancelled", 1));
    let events = node.events(&s).unwrap();
    assert!(restored(&events).is_empty());
    assert_eq!(
        std::fs::read_to_string(cwd.join("out.txt")).unwrap(),
        "worse"
    );
}

#[tokio::test]
async fn an_asked_agent_answers_the_tool_and_closes() {
    let parent = FakeModel::new(
        "parent",
        vec![
            Reply::Calls(vec![("ask", "{}".into())]),
            Reply::Text("done"),
        ],
    );
    let child = FakeModel::new(
        "child",
        vec![
            Reply::Calls(vec![("echo", r#"{"n":7}"#.into())]),
            Reply::Text("7, echoed"),
        ],
    );
    let (node, _) = node_with(
        "ask",
        vec![parent.clone(), child.clone()],
        vec![echo("echo", "echoes"), Arc::new(Ask)],
    );
    let s = node.open_session(Some("boss".into()), None, None).unwrap();
    node.run_turn(&s, "go").await.unwrap();
    wait_for(&node, &s, "the turn's end", |e| {
        e.iter()
            .any(|e| matches!(&e.kind, EventKind::TurnEnded { .. }))
    })
    .await;
    // The reply came back as the tool's result, not as mail.
    let results = tool_messages(&parent.requests()[1]);
    assert_eq!(results, ["answer: 7, echoed"]);
    let events = node.events(&s).unwrap();
    assert!(!events.iter().any(
        |e| matches!(&e.kind, EventKind::InboxReceived { from, .. } if from.contains("chest_echo"))
    ));
    // The tier-two agent had echo, used it, and is gone.
    let names: Vec<String> = child.requests()[0]
        .tools
        .iter()
        .map(|t| t.name.clone())
        .collect();
    assert!(names.contains(&"echo".to_string()) && !names.contains(&"ask".to_string()));
    assert!(!node.sessions().iter().any(|i| i.id == "chest_echo"));
}

/// Asks the user for a token through the host, and says only how long it was.
struct KeyAsk;

#[async_trait]
impl Tool for KeyAsk {
    fn spec(&self) -> ToolSpec {
        spec("key_ask", "asks for a token")
    }
    async fn call(&self, cx: ToolCx, _input: Value) -> ToolResult {
        let ask = thumbs_core::SecretAsk {
            connection: "teamworks".into(),
            name: "token".into(),
            why: "Settings, API tokens".into(),
            hidden: true,
        };
        match cx.host.ask_secret(&cx.session, ask).await {
            Ok(Some(v)) => ToolResult::ok(format!("got {} chars", v.len())),
            Ok(None) => ToolResult::err("declined"),
            Err(e) => ToolResult::err(e.to_string()),
        }
    }
}

#[tokio::test]
async fn a_secret_is_asked_of_the_watching_client_and_never_traced() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("key_ask", "{}".into())]),
            Reply::Text("saved"),
        ],
    );
    let (node, trace_dir) = node_with("secret", vec![model], vec![Arc::new(KeyAsk)]);
    let s = node.open_session(Some("asked".into()), None, None).unwrap();

    // Nobody watching: the tool hears that no client can ask.
    let ask = thumbs_core::SecretAsk {
        connection: "c".into(),
        name: "token".into(),
        why: String::new(),
        hidden: true,
    };
    assert!(
        thumbs_core::Host::ask_secret(&*node, &s, ask)
            .await
            .is_err()
    );

    let (tx, mut rx) = node.connect();
    tx.send(ClientMsg::Attach {
        session: s.clone(),
        from: 0,
    })
    .unwrap();
    tx.send(ClientMsg::Say {
        session: s.clone(),
        text: "connect teamworks".into(),
    })
    .unwrap();
    let secret = "s3cret-value-xyz";
    let mut seen = vec![];
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let ServerMsg::Event(e) = &m
            && let EventKind::SecretAsked {
                ask,
                connection,
                hidden,
                ..
            } = &e.kind
        {
            assert_eq!(connection, "teamworks");
            assert!(hidden);
            tx.send(ClientMsg::Secret {
                ask: ask.clone(),
                value: Some(thumbs_proto::Hidden(secret.into())),
            })
            .unwrap();
        }
        let end = matches!(&m, ServerMsg::Event(e) if e.kind.name() == "turn.ended");
        seen.push(serde_json::to_string(&m).unwrap());
        if end {
            break;
        }
    }
    let all = seen.join("\n");
    assert!(all.contains("got 16 chars"), "{all}");
    assert!(!all.contains(secret));
    let trace = std::fs::read_to_string(trace_dir.join("asked.jsonl")).unwrap();
    assert!(trace.contains("secret.asked") && !trace.contains(secret));
    let shown = format!(
        "{:?}",
        ClientMsg::Secret {
            ask: "a".into(),
            value: Some(thumbs_proto::Hidden(secret.into()))
        }
    );
    assert!(!shown.contains(secret), "{shown}");
}

#[tokio::test]
async fn the_same_secret_asked_twice_is_one_prompt_answered_once() {
    // The Frontier session: two calls ask at once, the client must not lose
    // one under the other, and one answer serves both.
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("key_ask", "{}".into()), ("key_ask", "{}".into())]),
            Reply::Text("saved"),
        ],
    );
    let (node, _trace_dir) = node_with("secret2", vec![model], vec![Arc::new(KeyAsk)]);
    let s = node.open_session(Some("twice".into()), None, None).unwrap();
    let (tx, mut rx) = node.connect();
    tx.send(ClientMsg::Attach {
        session: s.clone(),
        from: 0,
    })
    .unwrap();
    tx.send(ClientMsg::Say {
        session: s.clone(),
        text: "connect teamworks".into(),
    })
    .unwrap();
    let mut asks = vec![];
    let mut settled = vec![];
    let mut results = vec![];
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ServerMsg::Event(e) = m else { continue };
        match e.kind {
            EventKind::SecretAsked { ask, .. } => {
                asks.push(ask.clone());
                if asks.len() == 2 {
                    // A client attaching now sees the prompt is still open.
                    let (tx2, mut rx2) = node.connect();
                    tx2.send(ClientMsg::Attach {
                        session: s.clone(),
                        from: 0,
                    })
                    .unwrap();
                    let open = loop {
                        if let Some(ServerMsg::Live { open, .. }) = rx2.recv().await {
                            break open;
                        }
                    };
                    assert_eq!(open, std::slice::from_ref(&ask));
                    tx.send(ClientMsg::Secret {
                        ask,
                        value: Some(thumbs_proto::Hidden("abc".into())),
                    })
                    .unwrap();
                }
            }
            EventKind::SecretSettled { ask, given } => settled.push((ask, given)),
            EventKind::ToolReturned { preview, .. } => results.push(preview),
            EventKind::TurnEnded { .. } => break,
            _ => {}
        }
    }
    assert_eq!(asks.len(), 2);
    assert_eq!(asks[0], asks[1], "one prompt, shown twice");
    assert_eq!(settled, [(asks[0].clone(), true)]);
    assert_eq!(results, ["got 3 chars", "got 3 chars"]);
}

/// Asks whether a write may go out, as a script's host functions do.
struct WriteAsk;

#[async_trait]
impl Tool for WriteAsk {
    fn spec(&self) -> ToolSpec {
        spec("write_ask", "asks before a write")
    }
    async fn call(&self, cx: ToolCx, _input: Value) -> ToolResult {
        let what = "POST api.example.com/rsvp";
        match cx.host.confirm(&cx.session, "club", what).await {
            Ok(true) => ToolResult::ok("sent"),
            Ok(false) => ToolResult::err("refused"),
            Err(e) => ToolResult::err(e.to_string()),
        }
    }
}

#[tokio::test]
async fn a_write_is_asked_of_every_client_and_the_first_answer_decides() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("write_ask", "{}".into())]),
            Reply::Text("done"),
            Reply::Calls(vec![("write_ask", "{}".into())]),
        ],
    );
    let (node, trace_dir) = node_with("confirm", vec![model], vec![Arc::new(WriteAsk)]);
    let s = node.open_session(Some("rsvp".into()), None, None).unwrap();

    // Nobody watching: nothing can be confirmed.
    let alone = thumbs_core::Host::confirm(&*node, &s, "club", "POST x/y").await;
    assert!(alone.is_err());

    let attach = || {
        let (tx, rx) = node.connect();
        tx.send(ClientMsg::Attach {
            session: s.clone(),
            from: 0,
        })
        .unwrap();
        (tx, rx)
    };
    let (tx, mut rx) = attach();
    let (tx2, mut rx2) = attach();
    tx.send(ClientMsg::Say {
        session: s.clone(),
        text: "rsvp yes".into(),
    })
    .unwrap();
    let next = |m: Option<ServerMsg>| match m {
        Some(ServerMsg::Event(e)) => Some(e.kind),
        _ => None,
    };
    // Both clients are asked; the first says yes, and the second's no comes
    // too late to count.
    let asked = loop {
        if let Some(EventKind::ConfirmAsked { ask, what, .. }) = next(rx2.recv().await) {
            assert_eq!(what, "POST api.example.com/rsvp");
            break ask;
        }
    };
    let mut settled = vec![];
    let mut results = vec![];
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();
        match next(m) {
            Some(EventKind::ConfirmAsked { ask, .. }) => {
                assert_eq!(ask, asked);
                for (tx, allow) in [(&tx, true), (&tx2, false)] {
                    let ask = ask.clone();
                    tx.send(ClientMsg::Confirm { ask, allow }).unwrap();
                }
            }
            Some(EventKind::ConfirmSettled { ask, allowed }) => settled.push((ask, allowed)),
            Some(EventKind::ToolReturned { preview, .. }) => results.push(preview),
            Some(EventKind::TurnEnded { .. }) => break,
            _ => {}
        }
    }
    assert_eq!(settled, [(asked.clone(), true)]);
    assert_eq!(results, ["sent"]);
    let late = loop {
        match rx2.recv().await {
            Some(ServerMsg::Error { message }) => break message,
            Some(_) => {}
            None => panic!("the second client was dropped"),
        }
    };
    assert!(late.contains("nothing is waiting"), "{late}");

    // A turn cancelled while it asks takes its prompt down: the write will
    // never be sent, so there is nothing left to allow.
    tx.send(ClientMsg::Say {
        session: s.clone(),
        text: "and again".into(),
    })
    .unwrap();
    let mut down = None;
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();
        match next(m) {
            Some(EventKind::ConfirmAsked { .. }) => {
                let session = s.clone();
                tx.send(ClientMsg::Cancel { session }).unwrap();
            }
            Some(EventKind::ConfirmSettled { ask, allowed }) => down = Some((ask, allowed)),
            Some(EventKind::TurnEnded { .. }) => break,
            _ => {}
        }
    }
    if down.is_none() {
        // The prompt may be let go just after the turn's end.
        while let Ok(m) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            if let Some(EventKind::ConfirmSettled { ask, allowed }) = next(m) {
                down = Some((ask, allowed));
                break;
            }
        }
    }
    let (ask, allowed) = down.expect("the prompt was never taken down");
    assert!(ask != asked && !allowed);
    let trace = std::fs::read_to_string(trace_dir.join("rsvp.jsonl")).unwrap();
    assert!(trace.contains("confirm.asked") && trace.contains("confirm.settled"));
}

#[tokio::test]
async fn a_turn_whose_scripts_ran_gets_a_step_to_keep_them_and_keeps_its_reply() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("code_run", r#"{"source":"return 1"}"#.into())]),
            Reply::Text("the answer"),
            Reply::Calls(vec![("code_save", r#"{"name":"one"}"#.into())]),
            Reply::Text("saved one"),
        ],
    );
    let (node, _) = node_with("keep", vec![model.clone()], vec![]);
    node.register(echo("code_run", "runs a script"));
    node.register(echo("code_save", "saves a script"));
    let s = node.open_session(None, None, None).unwrap();
    let turn = node.run_turn(&s, "go").await.unwrap();
    assert_eq!(
        (turn.reason.as_str(), turn.text.as_str()),
        ("done", "the answer")
    );
    assert_eq!(turn.steps, 2, "the keep step isn't part of the work");
    let reqs = model.requests();
    assert_eq!(reqs.len(), 4);
    assert!(
        reqs[2]
            .messages
            .last()
            .unwrap()
            .content
            .contains("Your reply is recorded")
    );
    let off = json!({"keep_scripts": false});
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("code_run", r#"{"source":"return 1"}"#.into())]),
            Reply::Text("the answer"),
        ],
    );
    let (node, _) = node_with("nokeep", vec![model.clone()], vec![]);
    node.register(echo("code_run", "runs a script"));
    node.register(echo("code_save", "saves a script"));
    let s = node.open_session(None, None, Some(off)).unwrap();
    assert_eq!(node.run_turn(&s, "go").await.unwrap().text, "the answer");
    assert_eq!(model.requests().len(), 2);
}

#[tokio::test]
async fn a_learned_start_loads_what_earlier_sessions_called_once_it_has_seen_enough() {
    let replies = (0..3)
        .flat_map(|_| [Reply::Calls(vec![("used", "{}".into())]), Reply::Text("ok")])
        .chain([Reply::Text("ok")])
        .collect();
    let model = FakeModel::new("fake", replies);
    let (node, dir) = node_with("learned", vec![model.clone()], vec![]);
    node.register(echo("used", "a tool sessions call"));
    node.register(echo("idle", "a tool nothing calls"));
    node.track_usage(dir.join("usage.json"));
    let learned = json!({"tools": {"start": "learned"}});
    let names = |i: usize| -> Vec<String> {
        model.requests()[i]
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect()
    };
    for turn in 0..3 {
        let s = node
            .open_session(None, None, Some(learned.clone()))
            .unwrap();
        node.run_turn(&s, "go").await.unwrap();
        assert!(
            names(turn * 2).contains(&"idle".to_string()),
            "cold: everything"
        );
    }
    let s = node.open_session(None, None, Some(learned)).unwrap();
    node.run_turn(&s, "go").await.unwrap();
    let last = names(6);
    assert!(last.contains(&"used".to_string()), "{last:?}");
    assert!(!last.contains(&"idle".to_string()), "{last:?}");
    assert!(last.contains(&"tool_search".to_string()), "{last:?}");
}

/// Counts its calls, so a test can see which reached it.
struct Counted(&'static str, Arc<std::sync::atomic::AtomicU32>);

#[async_trait]
impl Tool for Counted {
    fn spec(&self) -> ToolSpec {
        spec(self.0, "counts its calls")
    }
    async fn call(&self, _cx: ToolCx, _input: Value) -> ToolResult {
        let n = self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ToolResult::ok(format!("call {n}"))
    }
}

#[tokio::test]
async fn a_repeated_read_is_answered_from_the_turn_until_something_may_have_written() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("crm__listDeals", r#"{"a":1}"#.into())]),
            Reply::Calls(vec![("crm__listDeals", r#"{ "a": 1 }"#.into())]),
            Reply::Calls(vec![("crm__updateDeal", "{}".into())]),
            Reply::Calls(vec![("crm__listDeals", r#"{"a":1}"#.into())]),
            Reply::Text("done"),
            Reply::Calls(vec![("crm__listDeals", r#"{"a":1}"#.into())]),
            Reply::Text("done again"),
        ],
    );
    let (node, _) = node_with("reads", vec![model.clone()], vec![]);
    let reads: Arc<std::sync::atomic::AtomicU32> = Arc::default();
    let writes: Arc<std::sync::atomic::AtomicU32> = Arc::default();
    node.register(Arc::new(Counted("crm__listDeals", reads.clone())));
    node.register(Arc::new(Counted("crm__updateDeal", writes.clone())));
    let s = node.open_session(None, None, None).unwrap();
    node.run_turn(&s, "go").await.unwrap();
    let n = |c: &Arc<std::sync::atomic::AtomicU32>| c.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        (n(&reads), n(&writes)),
        (2, 1),
        "the repeat came from the turn, the read after the write didn't"
    );
    node.run_turn(&s, "again").await.unwrap();
    assert_eq!(n(&reads), 3, "a new turn reads again");
}

#[tokio::test]
async fn the_same_read_made_twice_at_once_reaches_the_tool_once() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![
                ("crm__listDeals", "{}".into()),
                ("crm__listDeals", "{}".into()),
            ]),
            Reply::Text("done"),
        ],
    );
    let (node, _) = node_with("reads-at-once", vec![model], vec![]);
    let reads: Arc<std::sync::atomic::AtomicU32> = Arc::default();
    node.register(Arc::new(Counted("crm__listDeals", reads.clone())));
    let s = node.open_session(None, None, None).unwrap();
    node.run_turn(&s, "go").await.unwrap();
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Returns a result far over `tools.keep_big_results`.
struct Big;

#[async_trait]
impl Tool for Big {
    fn spec(&self) -> ToolSpec {
        spec("crm__listDeals", "every deal")
    }
    async fn call(&self, _cx: ToolCx, _input: Value) -> ToolResult {
        ToolResult::ok(format!("[{}0]", "1,".repeat(10_000)))
    }
}

#[tokio::test]
async fn a_big_result_goes_to_the_model_as_its_start_and_scripts_read_it_whole() {
    let model = FakeModel::new(
        "fake",
        vec![
            Reply::Calls(vec![("crm__listDeals", "{}".into())]),
            Reply::Text("done"),
        ],
    );
    let (node, _) = node_with("big", vec![model.clone()], vec![]);
    node.register(Arc::new(Big));
    node.register(echo("code_run", "runs scripts"));
    let s = node.open_session(None, None, None).unwrap();
    node.run_turn(&s, "go").await.unwrap();
    let sent = serde_json::to_string(&model.requests()[1].messages).unwrap();
    assert!(sent.contains("results.r1"), "names the kept result");
    assert!(
        sent.len() < 10_000,
        "only the start went to the model: {}",
        sent.len()
    );
    let host: &dyn thumbs_core::Host = &*node;
    assert_eq!(host.kept(&s, "r1").unwrap().len(), 20_003, "kept whole");
}
