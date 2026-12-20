//! The built `thumbs` binary end to end, against a scripted fake
//! OpenAI-compatible server: a tokio listener that answers each chat
//! completion with the next canned SSE stream and keeps what it was sent.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use thumbs_proto::{ClientMsg, EventKind, ServerMsg, to_line};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

const BIN: &str = env!("CARGO_BIN_EXE_thumbs");
const WAIT: Duration = Duration::from_secs(30);

enum Reply {
    Text(&'static str),
    Call(String, Value),
}

/// A fake model server.  Replies run in order; past the end it says "(done)".
struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl Fake {
    async fn start(script: Vec<Reply>) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut script = script.into_iter();
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_body(&mut sock).await;
                log.lock().unwrap().push(body);
                let reply = script.next().unwrap_or(Reply::Text("(done)"));
                sock.write_all(sse(reply).as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });
        Fake { url, seen }
    }

    fn requests(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }
}

async fn read_body(sock: &mut TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "client hung up mid-request");
        buf.extend_from_slice(&chunk[..n]);
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        let len: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
        while buf.len() < end + 4 + len {
            let n = sock.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
        }
        return serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap();
    }
}

fn sse(reply: Reply) -> String {
    let mut events = Vec::new();
    let finish = match reply {
        Reply::Text(t) => {
            let (a, b) = t.split_at(t.len() / 2);
            for part in [a, b] {
                events.push(json!({"choices": [{"index": 0, "delta": {"content": part}}]}));
            }
            "stop"
        }
        Reply::Call(name, args) => {
            events.push(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": "call_1", "type": "function",
                "function": {"name": name, "arguments": args.to_string()}
            }]}}]}));
            "tool_calls"
        }
    };
    events.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}));
    events.push(json!({"choices": [], "usage": {
        "prompt_tokens": 100, "completion_tokens": 10,
        "prompt_tokens_details": {"cached_tokens": 40}
    }}));
    let mut body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

/// A scratch directory with a working dir, a trace dir and a config file.
struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new(name: &str, config: &str) -> Scratch {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("thumbs-e2e-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(root.join("config.toml"), config).unwrap();
        Scratch { root }
    }
    fn work(&self) -> PathBuf {
        self.root.join("work")
    }
    fn traces(&self) -> PathBuf {
        self.root.join("traces")
    }
    /// `thumbs` with this scratch's config and trace dir, and the model
    /// pointed at `fake`.
    fn cmd(&self, fake: Option<&Fake>, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.arg("--config")
            .arg(self.root.join("config.toml"))
            .arg("--trace-dir")
            .arg(self.traces())
            .env("HOME", &self.root)
            .env("THUMBS_VAULT", self.root.join("vault.json"));
        let mut model = vec![];
        if let Some(f) = fake {
            model = vec![
                "--base-url".to_string(),
                f.url.clone(),
                "--model".into(),
                "fake".into(),
            ];
        }
        let sub = args[0];
        c.args(&args[..1]);
        if matches!(sub, "run" | "node") {
            c.args(&model).arg("--cwd").arg(self.work());
        }
        c.args(&args[1..]).kill_on_drop(true);
        c
    }
    async fn out(&self, fake: Option<&Fake>, args: &[&str]) -> Output {
        let o = timeout(WAIT, self.cmd(fake, args).output())
            .await
            .expect("thumbs took too long")
            .unwrap();
        assert!(
            o.status.success(),
            "thumbs {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        o
    }
    async fn text(&self, args: &[&str]) -> String {
        String::from_utf8(self.out(None, args).await.stdout).unwrap()
    }
}

fn tool_names(req: &Value) -> Vec<String> {
    req["tools"]
        .as_array()
        .map(|ts| {
            ts.iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn roles(req: &Value) -> Vec<String> {
    req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn run_json_calls_a_tool_and_the_trace_commands_read_it() {
    let fake = Fake::start(vec![
        Reply::Call("bash".into(), json!({"command": "echo hi > out.txt"})),
        Reply::Text("all done"),
    ])
    .await;
    let s = Scratch::new("run", "");
    let o = s
        .out(
            Some(&fake),
            &["run", "--json", "--tools", "pi", "make", "out.txt"],
        )
        .await;
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(r["text"], "all done");
    assert_eq!(r["reason"], "done");
    assert_eq!(r["steps"], 2);
    assert_eq!(r["tokens_in"], 200);
    assert_eq!(r["tokens_out"], 20);
    assert_eq!(r["cached"], 80);
    assert!(r["ms"].is_u64());
    let session = r["session"].as_str().unwrap().to_string();
    assert!(Path::new(r["trace"].as_str().unwrap()).is_file());
    assert_eq!(
        std::fs::read_to_string(s.work().join("out.txt")).unwrap(),
        "hi\n"
    );
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(stderr.contains("> bash"), "{stderr}");
    assert!(stderr.contains("all done"), "{stderr}");

    let reqs = fake.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(tool_names(&reqs[0]), ["bash", "edit", "read", "write"]);
    assert_eq!(reqs[0]["messages"][1]["content"], "make out.txt");
    assert_eq!(roles(&reqs[1]), ["system", "user", "assistant", "tool"]);

    let ls = s.text(&["trace", "ls"]).await;
    assert!(ls.contains(&session), "{ls}");
    let calls = s.text(&["trace", "calls", &session]).await;
    assert!(calls.contains("bash"), "{calls}");
    let show = s.text(&["trace", "show"]).await;
    assert!(
        show.contains("tool.called") || show.contains("bash"),
        "{show}"
    );
    let trace = std::fs::read_to_string(r["trace"].as_str().unwrap()).unwrap();
    let called = trace
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|e| e["kind"] == "tool.called")
        .unwrap();
    let why = s
        .text(&["trace", "why", &session, &called["seq"].to_string()])
        .await;
    assert!(why.contains("make out.txt"), "{why}");
    let stats = s.text(&["trace", "stats"]).await;
    assert!(stats.contains("bash"), "{stats}");
    let hits = s
        .text(&["trace", "search", "echo hi", "--kind", "tool.called"])
        .await;
    assert!(hits.contains(&session), "{hits}");
    let page = s.text(&["trace", "html", &session]).await;
    let html = std::fs::read_to_string(page.trim()).unwrap();
    assert!(html.contains("<html") && html.contains("bash"));
    let index = s.text(&["trace", "html"]).await;
    assert!(index.trim().ends_with("index.html"));
}

#[tokio::test]
async fn continue_resumes_the_conversation_from_the_trace() {
    let fake = Fake::start(vec![
        Reply::Call("write".into(), json!({"path": "a.txt", "content": "one"})),
        Reply::Text("wrote it"),
        Reply::Text("it says one"),
    ])
    .await;
    let s = Scratch::new("continue", "");
    s.out(
        Some(&fake),
        &["run", "--tools", "pi", "--session", "task1", "write a.txt"],
    )
    .await;
    let o = s
        .out(
            Some(&fake),
            &[
                "run",
                "--tools",
                "pi",
                "--json",
                "--continue",
                "--session",
                "task1",
                "what does it say?",
            ],
        )
        .await;
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(r["session"], "task1");
    assert_eq!(r["text"], "it says one");
    assert_eq!(r["steps"], 1);

    let reqs = fake.requests();
    let third = &reqs[2];
    assert_eq!(
        roles(third),
        ["system", "user", "assistant", "tool", "assistant", "user"]
    );
    let msgs = third["messages"].as_array().unwrap();
    assert_eq!(msgs[0], reqs[0]["messages"][0], "same system prompt");
    assert_eq!(msgs[1]["content"], "write a.txt");
    assert_eq!(msgs[4]["content"], "wrote it");
    assert_eq!(msgs[5]["content"], "what does it say?");
    assert_eq!(tool_names(third), tool_names(&reqs[0]));

    let trace = std::fs::read_to_string(s.traces().join("task1.jsonl")).unwrap();
    let kinds: Vec<String> = trace
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["kind"].to_string())
        .collect();
    assert_eq!(kinds.iter().filter(|k| *k == "\"turn.started\"").count(), 2);
    assert_eq!(
        kinds.iter().filter(|k| *k == "\"session.opened\"").count(),
        1
    );

    let o = s
        .out(Some(&fake), &["run", "--continue", "--json", "and now?"])
        .await;
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(r["session"], "task1", "--continue alone takes the newest");
}

#[tokio::test]
async fn run_verify_scores_each_write_and_puts_back_the_best() {
    let fake = Fake::start(vec![
        Reply::Call(
            "write".into(),
            json!({"path": "a.txt", "content": "2 failed, 2 passed in 0.1s"}),
        ),
        Reply::Call(
            "write".into(),
            json!({"path": "a.txt", "content": "3 failed, 1 passed in 0.1s"}),
        ),
        Reply::Text("unreached"),
    ])
    .await;
    let config = "[verify]\nstop_after_no_gain = 2\nrestore_best = true\n";
    let s = Scratch::new("verify", config);
    std::fs::write(s.work().join("a.txt"), "1 failed, 1 passed in 0.1s").unwrap();
    let o = s
        .out(
            Some(&fake),
            &[
                "run",
                "--tools",
                "pi",
                "--json",
                "--verify",
                "cat a.txt; exit 1",
                "fix a.txt",
            ],
        )
        .await;
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(r["reason"], "done: stop_after_no_gain");
    assert_eq!(r["steps"], 2);
    assert_eq!(fake.requests().len(), 2);
    assert_eq!(
        std::fs::read_to_string(s.work().join("a.txt")).unwrap(),
        "1 failed, 1 passed in 0.1s",
        "neither write beat the baseline's 0.5"
    );
    let trace = std::fs::read_to_string(r["trace"].as_str().unwrap()).unwrap();
    let events: Vec<Value> = trace
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let whys: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"] == "verify.ran")
        .map(|e| e["why"].as_str().unwrap())
        .collect();
    assert_eq!(whys, ["start", "change", "change"]);
    let back = events
        .iter()
        .find(|e| e["kind"] == "files.restored")
        .unwrap();
    assert_eq!(back["files"], json!(["a.txt"]));
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(stderr.contains("= restored a.txt"), "{stderr}");
}

/// Reads lines from a child's stdout as server messages.
struct Lines {
    inner: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
}

impl Lines {
    async fn next(&mut self) -> ServerMsg {
        let line = timeout(WAIT, self.inner.next_line())
            .await
            .expect("no message from the node")
            .unwrap()
            .expect("the node closed stdout");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"))
    }
}

#[tokio::test]
async fn node_stdio_speaks_the_protocol_and_exits_when_stdin_closes() {
    let fake = Fake::start(vec![
        Reply::Call("bash".into(), json!({"command": "echo from-stdio"})),
        Reply::Text("hello there"),
    ])
    .await;
    // The fake model answers in order, so no goal call may take a reply.
    let s = Scratch::new("stdio", "goals = false\n");
    let mut child = s
        .cmd(Some(&fake), &["node", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = Lines {
        inner: BufReader::new(child.stdout.take().unwrap()).lines(),
    };
    let send = |m: ClientMsg| format!("{}\n", to_line(&m));
    stdin
        .write_all(
            send(ClientMsg::Hello {
                client: "test".into(),
                filter: None,
            })
            .as_bytes(),
        )
        .await
        .unwrap();
    assert!(
        matches!(lines.next().await, ServerMsg::Welcome { sessions, .. } if sessions[0].id == "main")
    );
    stdin.write_all(b"not json\n").await.unwrap();
    assert!(matches!(lines.next().await, ServerMsg::Error { .. }));
    stdin
        .write_all(
            send(ClientMsg::Attach {
                session: "main".into(),
                from: 0,
            })
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut kinds = vec![];
    loop {
        match lines.next().await {
            ServerMsg::Event(e) => kinds.push(e.kind.name()),
            ServerMsg::Live { .. } => break,
            m => panic!("unexpected {m:?}"),
        }
    }
    assert_eq!(kinds, ["session.opened"]);
    stdin
        .write_all(
            send(ClientMsg::Say {
                session: "main".into(),
                text: "hi".into(),
            })
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut text = String::new();
    loop {
        let ServerMsg::Event(e) = lines.next().await else {
            continue;
        };
        kinds.push(e.kind.name());
        match e.kind {
            EventKind::TextDelta { text: t } => text.push_str(&t),
            EventKind::TurnEnded { reason, .. } => {
                assert_eq!(reason, "done");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(text, "hello there");
    for k in [
        "inbox.received",
        "turn.started",
        "model.called",
        "tool.called",
        "tool.returned",
        "text.delta",
        "message",
    ] {
        assert!(kinds.contains(&k), "no {k} in {kinds:?}");
    }
    // The built-ins, the trace tools, `run`, the four builder tools and the
    // five for an API: adapter_map, api_map, adapter_ops, tool_save, sign_in,
    // code mode's code_run and code_save, the researcher's five:
    // adapter_research, credential_ask, note, fetch, site_scan,
    // browser_teach, and the packed connectors' twelve: six tools and three
    // building blocks for GitHub, what Anthropic and OpenAI have cost, and
    // Artificial Analysis's model ratings.
    // Eight of those, the tools that map a site, are the researcher's
    // alone: a person's session doesn't list them.
    let names = tool_names(&fake.requests()[0]);
    assert_eq!(names.len(), 39);
    for hidden in ["api_map", "adapter_map", "adapter_ops", "adapter_test"] {
        assert!(!names.iter().any(|n| n == hidden), "{hidden} is listed");
    }
    assert!(names.iter().any(|n| n == "adapter_research"));
    drop(stdin);
    let status = timeout(WAIT, child.wait()).await.unwrap().unwrap();
    assert!(status.success());
}

async fn http_node(s: &Scratch, fake: &Fake) -> (Child, String) {
    let mut child = s
        .cmd(Some(fake), &["node", "--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = timeout(WAIT, out.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ws = first
        .split_whitespace()
        .find_map(|w| w.strip_prefix("ws://"))
        .map(|w| format!("ws://{}", w.trim_end_matches([')', ','])))
        .unwrap_or_else(|| panic!("no ws url in {first:?}"));
    tokio::spawn(async move { while let Ok(Some(_)) = out.next_line().await {} });
    (child, ws)
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn ws_send(ws: &mut Ws, m: ClientMsg) {
    ws.send(Message::Text(to_line(&m).into())).await.unwrap();
}

async fn ws_next(ws: &mut Ws) -> ServerMsg {
    loop {
        let frame = timeout(WAIT, ws.next())
            .await
            .expect("no frame from the node")
            .unwrap()
            .unwrap();
        if let Message::Text(t) = frame {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

async fn ws_client(url: &str) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    ws_send(
        &mut ws,
        ClientMsg::Hello {
            client: "test".into(),
            filter: None,
        },
    )
    .await;
    assert!(matches!(ws_next(&mut ws).await, ServerMsg::Welcome { .. }));
    ws_send(
        &mut ws,
        ClientMsg::Attach {
            session: "main".into(),
            from: 0,
        },
    )
    .await;
    while !matches!(ws_next(&mut ws).await, ServerMsg::Live { .. }) {}
    ws
}

/// Every event up to and including the turn's end.
async fn until_turn_ends(ws: &mut Ws) -> Vec<thumbs_proto::Event> {
    let mut events = vec![];
    loop {
        if let ServerMsg::Event(e) = ws_next(ws).await {
            let end = matches!(e.kind, EventKind::TurnEnded { .. });
            events.push(e);
            if end {
                return events;
            }
        }
    }
}

#[tokio::test]
async fn two_websocket_clients_see_the_same_events_in_the_same_order() {
    let fake = Fake::start(vec![
        Reply::Call("ls".into(), json!({})),
        Reply::Text("listed the directory for you"),
    ])
    .await;
    let s = Scratch::new("ws", "");
    std::fs::write(s.work().join("seen.txt"), "x").unwrap();
    let (_node, url) = http_node(&s, &fake).await;
    let mut a = ws_client(&url).await;
    let mut b = ws_client(&url).await;
    ws_send(
        &mut b,
        ClientMsg::Say {
            session: "main".into(),
            text: "list it".into(),
        },
    )
    .await;
    let (ea, eb) = tokio::join!(until_turn_ends(&mut a), until_turn_ends(&mut b));
    assert_eq!(ea, eb);
    assert!(ea.iter().any(|e| e.kind.name() == "text.delta"));
    let returned = ea
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolReturned { preview, .. } => Some(preview.clone()),
            _ => None,
        })
        .unwrap();
    assert!(returned.contains("seen.txt"), "{returned}");

    let spec: thumbs_proto::ToolSpec = serde_json::from_value(json!({
        "name": "shout", "description": "upper-cases its input",
        "input_schema": {"type": "object"}
    }))
    .unwrap();
    ws_send(
        &mut a,
        ClientMsg::ToolsPut {
            spec,
            source: thumbs_proto::ToolSource::Command {
                command: "tr a-z A-Z".into(),
            },
        },
    )
    .await;
    let tools = loop {
        if let ServerMsg::Tools { tools } = ws_next(&mut a).await {
            break tools;
        }
    };
    let shout = tools.iter().find(|t| t.name == "shout").unwrap();
    assert_eq!(shout.source, "script");
}

/// The echo MCP server, built once for every test here: a build relinks
/// it, which leaves it missing for a moment under a test starting it.
fn mcp_echo() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT.get_or_init(build_mcp_echo).clone()
}

fn build_mcp_echo() -> PathBuf {
    let profile_dir = Path::new(BIN).parent().unwrap();
    let target = profile_dir.parent().unwrap();
    let release = profile_dir.file_name().unwrap() == "release";
    let mut c = std::process::Command::new(std::env::var("CARGO").unwrap_or("cargo".into()));
    c.args(["build", "-q", "-p", "thumbs-mcp", "--example", "mcp_echo"])
        .env("CARGO_TARGET_DIR", target);
    if release {
        c.arg("--release");
    }
    let status = c.status().unwrap();
    assert!(status.success(), "building mcp_echo failed");
    // Every build, even one with nothing to do, links the example anew, so
    // a test in another process building it can leave the path missing for
    // a moment.  Each process runs a copy of its own.
    let built = profile_dir.join("examples/mcp_echo");
    let mine = std::env::temp_dir().join(format!("thumbs-mcp-echo-{}", std::process::id()));
    for _ in 0..50 {
        if std::fs::copy(&built, &mine).is_ok() {
            return mine;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("couldn't copy {}", built.display())
}

#[tokio::test]
async fn an_mcp_server_from_the_config_is_listed_and_callable() {
    let echo = mcp_echo();
    let config = format!(
        "[[mcp]]\nname = \"echo\"\ncommand = {:?}\n",
        echo.display().to_string()
    );
    let s = Scratch::new("mcp", &config);
    let listed = s.out(None, &["tools"]).await;
    let tools = String::from_utf8(listed.stdout).unwrap();
    let why = String::from_utf8_lossy(&listed.stderr).to_string();
    let name = tools
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .find(|n| n.contains("echo"))
        .unwrap_or_else(|| panic!("no echo tool in\n{tools}\nstderr:\n{why}"))
        .to_string();
    assert!(tools.contains("mcp:echo"), "{tools}");
    let probe = s.text(&["mcp", "probe", "echo"]).await;
    assert!(probe.contains(&name), "{probe}");

    let fake = Fake::start(vec![
        Reply::Call(name.clone(), json!({"text": "ping-through-mcp"})),
        Reply::Text("echoed"),
    ])
    .await;
    let o = s
        .out(Some(&fake), &["run", "--json", "echo something"])
        .await;
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(r["text"], "echoed");
    let reqs = fake.requests();
    assert!(tool_names(&reqs[0]).contains(&name));
    let tool_msg = reqs[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    assert!(
        tool_msg["content"]
            .as_str()
            .unwrap()
            .contains("ping-through-mcp"),
        "{tool_msg}"
    );
}

#[tokio::test]
async fn a_profile_swaps_the_model() {
    let fake = Fake::start(vec![Reply::Text("from the profile")]).await;
    let config = format!(
        "[model]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"nowhere\"\n\n[profiles.fake.model]\nbase_url = {:?}\nmodel = \"profiled\"\n",
        fake.url
    );
    let s = Scratch::new("profile", &config);
    let o = timeout(
        WAIT,
        s.cmd(None, &["run", "--profile", "fake", "--json", "hi"])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(r["text"], "from the profile");
    assert_eq!(fake.requests()[0]["model"], "profiled");
}

/// One build runs Pi's prompt, tool text and edit from an ablation file,
/// with text files kept beside the config rather than in the tree.
#[tokio::test]
async fn an_ablation_config_swaps_the_prompt_tool_text_and_edit() {
    let fake = Fake::start(vec![
        Reply::Call(
            "edit".into(),
            json!({"path": "a.txt", "oldText": "one", "newText": "two"}),
        ),
        Reply::Text("gave up"),
    ])
    .await;
    let s = Scratch::new(
        "ablation",
        r#"
system_prompt_file = "system.txt"
tool_text_file = "tools.json"
tool_order = ["read", "bash", "edit", "write"]
error_prefix = false

[guards]
repeats = false
streak_note = 0
stuck_after = 0
streak_stuck = 0

[builtins]
edit = "strict"
bash_output = "tail"
"#,
    );
    std::fs::write(
        s.root.join("system.txt"),
        "other harness\n\n<cwd>\n{cwd}\n</cwd>",
    )
    .unwrap();
    let tools = json!({"edit": {"description": "edit, in other words"}});
    std::fs::write(s.root.join("tools.json"), tools.to_string()).unwrap();
    std::fs::write(s.work().join("a.txt"), "one").unwrap();
    s.out(Some(&fake), &["run", "--tools", "pi", "change it"])
        .await;
    let reqs = fake.requests();
    let work = s.work().canonicalize().unwrap();
    assert_eq!(
        reqs[0]["messages"][0]["content"],
        format!("other harness\n\n<cwd>\n{}\n</cwd>", work.display())
    );
    assert_eq!(tool_names(&reqs[0]), ["read", "bash", "edit", "write"]);
    let edit = &reqs[0]["tools"][2]["function"];
    assert_eq!(edit["description"], "edit, in other words");
    assert!(
        reqs[0]["tools"][1]["function"]["description"]
            .as_str()
            .unwrap()
            .contains("last 2000 lines")
    );
    let result = reqs[1]["messages"][3]["content"].as_str().unwrap();
    assert!(
        result.starts_with("Validation failed for tool \"edit\":"),
        "strict edit, no error prefix: {result}"
    );
    assert_eq!(
        std::fs::read_to_string(s.work().join("a.txt")).unwrap(),
        "one"
    );
}

/// A site with a published API, as far as the connect demo goes: its
/// description, one public operation and a commits list.
async fn fake_site() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let doc = json!({
        "openapi": "3.0.3",
        "servers": [{"url": base}],
        "paths": {
            "/repos/{owner}/{repo}/commits": {"get": {"operationId": "repos/list-commits",
                "summary": "List commits",
                "parameters": [{"name": "per_page", "in": "query"}]}},
            "/repos/{owner}/{repo}/pulls": {"get": {"operationId": "pulls/list",
                "summary": "List pull requests",
                "parameters": [{"name": "state", "in": "query"}]}}
        }
    })
    .to_string();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let doc = doc.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let body = if path == "/openapi.json" {
                    doc
                } else if path.starts_with("/repos/lloyd/lantern/commits") {
                    json!([{"sha": "40be13b0", "commit": {"message": "Merge integers\n\nmore"}}])
                        .to_string()
                } else if path.starts_with("/repos/lloyd/lantern/pulls") {
                    json!([{"number": 7, "title": "Faster tables"}]).to_string()
                } else {
                    "{}".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    base
}

const PULSE: &str = r#"
local got = parallel({
  function() return ops.repos_list_commits{owner = args.owner, repo = args.repo, per_page = 5}.body end,
  function() return ops.pulls_list{owner = args.owner, repo = args.repo, state = "open"}.body end,
})
return {last = got[1][1].sha, open_pulls = #got[2]}
"#;

/// The connect demo through the binary, with the model scripted: the
/// profile's start list, mapping a site, a tool written, tested and saved,
/// then a second turn finding the saved tool with search and calling it.
#[tokio::test]
async fn the_connect_profile_maps_a_site_saves_a_tool_and_reuses_it() {
    let site = fake_site().await;
    let prompt = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/connect.txt");
    let s = Scratch::new(
        "connect",
        &format!(
            "[profiles.connect]\nsystem_prompt_file = {:?}\n[profiles.connect.tools]\n\
             start = [\"adapter_map\", \"adapter_ops\", \"adapter_test\", \"tool_save\", \"sign_in\"]\n",
            prompt.display().to_string()
        ),
    );
    let args = json!({"owner": "lloyd", "repo": "lantern"});
    let fake = Fake::start(vec![
        Reply::Call(
            "tool_search".into(),
            json!({"looking_for": "recent commits in a github repo", "goal": "answer the user"}),
        ),
        Reply::Call(
            "adapter_map".into(),
            json!({"name": "hub", "spec_url": format!("{site}/openapi.json")}),
        ),
        Reply::Call(
            "adapter_test".into(),
            json!({"adapter": "hub", "source": PULSE, "live": true, "args": args}),
        ),
        Reply::Call(
            "tool_save".into(),
            json!({"adapter": "hub", "name": "repo_pulse",
                   "description": "A repository's latest commit and how many pull requests are open",
                   "input": {"type": "object", "properties": {"owner": {"type": "string"}, "repo": {"type": "string"}}},
                   "source": PULSE}),
        ),
        Reply::Text("One open pull request; the last commit is 40be13b0."),
        Reply::Call(
            "tool_search".into(),
            json!({"looking_for": "repository latest commit and open pull requests", "goal": "answer again"}),
        ),
        Reply::Call(
            "tool_call".into(),
            json!({"name": "hub_repo_pulse", "input": args}),
        ),
        Reply::Text("Still one open."),
    ])
    .await;
    let home = s.root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let run = |text: &'static str, more: bool| {
        let mut c = s.cmd(Some(&fake), &["run", "--json"]);
        c.arg("--profile").arg("connect");
        if more {
            c.arg("--continue");
        }
        c.arg(text).env("HOME", &home).env("NO_PROXY", "127.0.0.1");
        c
    };
    for (text, more) in [("What's new in lloyd/lantern?", false), ("And now?", true)] {
        let o = timeout(WAIT, run(text, more).output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            o.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }
    let reqs = fake.requests();
    // The start list, not the site's tools, is what the model is shown.
    let first = tool_names(&reqs[0]);
    assert!(first.contains(&"adapter_map".to_string()), "{first:?}");
    assert!(!first.iter().any(|n| n.starts_with("hub_")), "{first:?}");
    assert!(
        reqs[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("tools you build yourself")
    );
    let result = |i: usize| -> String {
        let msgs = reqs[i]["messages"].as_array().unwrap();
        msgs.last().unwrap()["content"]
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    assert!(result(2).contains("2 operations"), "{}", result(2));
    assert!(result(3).contains("\"open_pulls\": 1"), "{}", result(3));
    assert!(
        result(6).contains("hub_repo_pulse"),
        "search: {}",
        result(6)
    );
    assert!(result(7).contains("40be13b0"), "saved tool: {}", result(7));
    assert!(
        home.join(".thumbs/adapters/hub/tools/repo_pulse.lua")
            .exists()
    );
}

#[tokio::test]
async fn code_mode_calls_tools_from_a_script_and_saves_it_as_a_tool() {
    let echo = mcp_echo();
    let config = format!(
        "[[mcp]]\nname = \"echo\"\ncommand = {:?}\n[profiles.code.tools]\nstart = [\"code_run\", \"code_save\"]\n",
        echo.display().to_string()
    );
    let s = Scratch::new("code", &config);
    let listed = s.out(None, &["tools"]).await;
    let tools = String::from_utf8(listed.stdout).unwrap();
    let why = String::from_utf8_lossy(&listed.stderr).to_string();
    let name = tools
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .find(|n| n.contains("echo"))
        .unwrap_or_else(|| panic!("no echo tool in\n{tools}\nstderr:\n{why}"))
        .to_string();
    let src = format!(
        "local r = parallel{{\n\
           function() return tools.call({name:?}, {{text = 'one-' .. args.x}}) end,\n\
           function() return tools[{name:?}]{{text = 'two-' .. args.x}} end,\n\
         }}\n\
         local ok, err = pcall(tools.call, 'no_such_tool', {{}})\n\
         return {{a = r[1], b = r[2], caught = not ok}}"
    );
    let fake = Fake::start(vec![
        Reply::Call(
            "code_run".into(),
            json!({"source": src, "args": {"x": "first"}}),
        ),
        Reply::Call(
            "code_save".into(),
            json!({"name": "echo_twice", "description": "Echoes x twice", "source": src,
                   "input": {"type": "object", "properties": {"x": {"type": "string"}}}}),
        ),
        Reply::Call(
            "tool_search".into(),
            json!({"looking_for": "echo something twice", "goal": "echo"}),
        ),
        Reply::Call(
            "tool_call".into(),
            json!({"name": "echo_twice", "input": {"x": "saved"}}),
        ),
        Reply::Text("echoed"),
        // A new node finds the script it saved.
        Reply::Call(
            "tool_search".into(),
            json!({"looking_for": "echo something twice", "goal": "echo"}),
        ),
        Reply::Call(
            "tool_call".into(),
            json!({"name": "echo_twice", "input": {"x": "later"}}),
        ),
        Reply::Text("echoed again"),
    ])
    .await;
    let home = s.root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    for text in ["echo twice", "echo twice again"] {
        let mut c = s.cmd(Some(&fake), &["run", "--json", "--profile", "code", text]);
        c.env("HOME", &home);
        let o = timeout(WAIT, c.output()).await.unwrap().unwrap();
        assert!(
            o.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }
    assert!(home.join(".thumbs/scripts/echo_twice.lua").exists());
    let reqs = fake.requests();
    let first = tool_names(&reqs[0]);
    assert!(first.contains(&"code_run".to_string()), "{first:?}");
    assert!(!first.contains(&name), "{first:?}");
    let result = |i: usize| -> String {
        let msgs = reqs[i]["messages"].as_array().unwrap();
        msgs.last().unwrap()["content"]
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    let run = result(1);
    assert!(
        run.contains("one-first") && run.contains("two-first") && run.contains("\"caught\": true"),
        "{run}"
    );
    assert!(result(2).contains("saved echo_twice"), "{}", result(2));
    assert!(result(3).contains("echo_twice"), "search: {}", result(3));
    let saved = result(4);
    assert!(
        saved.contains("one-saved") && saved.contains("two-saved"),
        "{saved}"
    );
    let later = result(7);
    assert!(
        later.contains("one-later") && later.contains("two-later"),
        "{later}"
    );
}

/// A fake model for a session and the researcher it starts, which run at
/// once: a request whose messages hold the researcher's task gets the
/// researcher's script, any other the main one.  `{SITE}` in a call's
/// arguments becomes the site's base, known only once the node is up.
struct TwoFakes {
    url: String,
    seen: Arc<Mutex<Vec<(bool, Value)>>>,
    site: Arc<Mutex<String>>,
}

impl TwoFakes {
    async fn start(main: Vec<Reply>, research: Vec<Reply>) -> TwoFakes {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let site = Arc::new(Mutex::new(String::new()));
        let (log, base) = (seen.clone(), site.clone());
        tokio::spawn(async move {
            let mut main = main.into_iter();
            let mut research = research.into_iter();
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_body(&mut sock).await;
                let mine = body["messages"]
                    .to_string()
                    .contains("You connect a website");
                log.lock().unwrap().push((mine, body));
                let next = if mine { research.next() } else { main.next() };
                let reply = match next.unwrap_or(Reply::Text("(done)")) {
                    Reply::Call(name, args) => {
                        let site = base.lock().unwrap().clone();
                        let text = args.to_string().replace("{SITE}", &site);
                        Reply::Call(name, serde_json::from_str(&text).unwrap())
                    }
                    r => r,
                };
                sock.write_all(sse(reply).as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });
        TwoFakes { url, seen, site }
    }

    /// The last message of each request, researcher's or not.
    fn results(&self, researcher: bool) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _)| *r == researcher)
            .map(|(_, b)| {
                let m = b["messages"].as_array().unwrap();
                m.last().unwrap()["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    }
}

const NEXT_GAME: &str = r#"
local me = ops.me{}.body
local fns = {}
for i, t in ipairs(me.teams) do
  fns[i] = function() return {team = t.name, events = ops.events{team = t.id}.body.events} end
end
local best
for _, r in ipairs(parallel(fns)) do
  for _, e in ipairs(r.events) do
    if e.title:sub(1, 3) == "vs " and (best == nil or e.start < best.start) then
      best = {team = r.team, start = e.start, title = e.title, place = e.place}
    end
  end
end
return best
"#;

/// What the researcher writes for the club site, read from "an open source
/// client": a JSON login the harness replays, a bearer token, two calls.
fn club_manifest(host: &str) -> String {
    format!(
        r#"return {{
  name = "teamworks", description = "A club's teams and schedule",
  hosts = {{"{host}"}},
  base_url = "http://{host}/site",
  auth = {{
    login = {{url = "http://{host}/site/api/login", headers = {{["Content-Type"] = "application/json"}},
             body = '{{"email": "{{{{cred:email}}}}", "password": "{{{{cred:password}}}}"}}'}},
    token = {{json = "auth.access_token"}},
    send = {{header = "Authorization", prefix = "Bearer "}},
  }},
  operations = {{
    me = {{path = "/api/me", description = "The account and its teams"}},
    events = {{path = "/api/teams/{{team}}/events", query = {{"from", "to"}}, description = "A team's events"}},
  }},
}}"#
    )
}

/// The whole demo with the model scripted: the main session finds no tool
/// and hands the site to a researcher, which writes an adapter, has the
/// harness ask the watching client for the login, tests a Lua tool live
/// and saves it; its report wakes the main session, which finds the saved
/// tool and answers.  The password is in no trace.
#[tokio::test]
async fn a_researcher_builds_a_signed_in_tool_for_a_site_and_the_main_session_uses_it() {
    let prompt = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/connect.txt");
    let s = Scratch::new(
        "research",
        &format!(
            "goals = false\n[profiles.connect]\nsystem_prompt_file = {:?}\n[profiles.connect.tools]\n\
             start = [\"adapter_map\", \"adapter_ops\", \"adapter_test\", \"tool_save\", \
             \"sign_in\", \"adapter_research\"]\n",
            prompt.display().to_string()
        ),
    );
    let fakes = TwoFakes::start(
        vec![
            Reply::Call(
                "tool_search".into(),
                json!({"looking_for": "next soccer game on teamworks", "goal": "answer"}),
            ),
            Reply::Call(
                "adapter_research".into(),
                json!({"site": "teamworks.com", "name": "teamworks", "goal": "the next game"}),
            ),
            Reply::Text("A researcher is connecting Teamworks."),
            Reply::Call(
                "tool_search".into(),
                json!({"looking_for": "next game teamworks", "goal": "answer"}),
            ),
            Reply::Call(
                "tool_call".into(),
                json!({"name": "teamworks_next_game", "input": {}}),
            ),
            Reply::Text("Saturday: vs Real Salt Lake U17."),
        ],
        vec![
            Reply::Call(
                "note".into(),
                json!({"text": "No public API; reading an open source client"}),
            ),
            Reply::Call(
                "adapter_write".into(),
                json!({"name": "teamworks", "manifest": club_manifest("{SITE}")}),
            ),
            Reply::Call(
                "credential_ask".into(),
                json!({"connection": "teamworks", "name": "cred:email", "why": "Your Teamworks login"}),
            ),
            Reply::Call(
                "credential_ask".into(),
                json!({"connection": "teamworks", "name": "cred:password", "why": "Your Teamworks login"}),
            ),
            Reply::Call(
                "adapter_test".into(),
                json!({"adapter": "teamworks", "source": NEXT_GAME, "live": true}),
            ),
            Reply::Call(
                "tool_save".into(),
                json!({"adapter": "teamworks", "name": "next_game",
                       "description": "The next game across the user's teams: when, where, who",
                       "input": {"type": "object"}, "source": NEXT_GAME}),
            ),
            Reply::Text("Made teamworks_next_game; it answers live."),
        ],
    )
    .await;
    let home = s.root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut child = Command::new(BIN)
        .arg("--config")
        .arg(s.root.join("config.toml"))
        .arg("--trace-dir")
        .arg(s.traces())
        .args(["node", "--base-url", &fakes.url, "--model", "fake", "--cwd"])
        .arg(s.work())
        .args([
            "--profile",
            "connect",
            "--listen",
            "127.0.0.1:0",
            "--test-site",
        ])
        .env("HOME", &home)
        .env("THUMBS_VAULT", home.join(".thumbs/vault.json"))
        .env("NO_PROXY", "127.0.0.1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = timeout(WAIT, out.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ws = first
        .split_whitespace()
        .find_map(|w| w.strip_prefix("ws://"))
        .map(|w| format!("ws://{}", w.trim_end_matches([')', ','])))
        .unwrap_or_else(|| panic!("no ws url in {first:?}"));
    let host = ws
        .trim_start_matches("ws://")
        .split('/')
        .next()
        .unwrap()
        .to_string();
    tokio::spawn(async move { while let Ok(Some(_)) = out.next_line().await {} });
    *fakes.site.lock().unwrap() = host.clone();

    let mut app = ws_client(&ws).await;
    ws_send(
        &mut app,
        ClientMsg::Say {
            session: "main".into(),
            text: "When is my kid's next soccer game?".into(),
        },
    )
    .await;
    let password = thumbs_script::testsite::PASSWORD;
    let mut statuses = vec![];
    let mut turns = 0;
    let mut answer = String::new();
    while turns < 2 {
        let ServerMsg::Event(e) = ws_next(&mut app).await else {
            continue;
        };
        match e.kind {
            EventKind::SecretAsked { ask, name, .. } => {
                let value = if name == "cred:email" {
                    thumbs_script::testsite::EMAIL
                } else {
                    password
                };
                ws_send(
                    &mut app,
                    ClientMsg::Secret {
                        ask,
                        value: Some(thumbs_proto::Hidden(value.into())),
                    },
                )
                .await;
            }
            EventKind::ScriptStep { what, text, .. } if what == "status" => statuses.push(text),
            EventKind::Message { role, text, .. } if role == "assistant" => answer = text,
            EventKind::TurnEnded { .. } => turns += 1,
            _ => {}
        }
    }
    let research = fakes.results(true);
    assert!(
        research
            .iter()
            .any(|r| r.contains("Saved and loaded teamworks")),
        "{research:#?}"
    );
    assert!(
        research.iter().any(|r| r.contains("vs Real Salt Lake U17")),
        "{research:#?}"
    );
    let main = fakes.results(false);
    assert!(
        main.iter().any(|r| r.contains("vs Real Salt Lake U17")),
        "{main:#?}"
    );
    assert_eq!(answer, "Saturday: vs Real Salt Lake U17.");
    let shown = statuses.join("\n");
    for line in [
        "Researching how to connect teamworks.com",
        "No public API; reading an open source client",
        "Saved your teamworks password",
    ] {
        assert!(shown.contains(line), "no {line:?} in\n{shown}");
    }
    for f in std::fs::read_dir(s.traces()).unwrap() {
        let text = std::fs::read_to_string(f.unwrap().path()).unwrap_or_default();
        assert!(!text.contains(password), "the password is in a trace");
    }
    assert!(
        home.join(".thumbs/adapters/teamworks/tools/next_game.lua")
            .exists()
    );
}
