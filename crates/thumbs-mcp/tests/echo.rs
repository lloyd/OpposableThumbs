//! thumbs-mcp against the `mcp_echo` example server: in process over a duplex
//! pipe, as a spawned child process, and behind a minimal HTTP endpoint.

#[allow(dead_code)]
#[path = "../examples/mcp_echo.rs"]
mod mcp_echo;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Host, Tool, ToolCx, ToolResult};
use thumbs_mcp::{McpServer, McpServerConfig, connect, connect_io};
use thumbs_proto::{EventKind, Seq, SessionId, SessionInfo, ToolSource, ToolSpec};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// MCP tools never reach back into the node, so every method is unused.
struct NoHost;

#[async_trait]
impl Host for NoHost {
    async fn invoke(&self, _: &ToolCx, _: &str, _: Value) -> ToolResult {
        unreachable!()
    }
    fn emit(&self, _: &SessionId, _: Option<Seq>, _: EventKind) -> Seq {
        0
    }
    async fn spawn_agent(
        &self,
        _: &SessionId,
        _: &str,
        _: &str,
        _: Option<Value>,
    ) -> anyhow::Result<SessionId> {
        unreachable!()
    }
    async fn send(&self, _: &SessionId, _: &str, _: &str) -> anyhow::Result<()> {
        unreachable!()
    }
    fn sessions(&self) -> Vec<SessionInfo> {
        Vec::new()
    }
    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }
    async fn put_tool(&self, _: ToolSpec, _: ToolSource) -> anyhow::Result<u32> {
        unreachable!()
    }
    fn trace_dir(&self) -> PathBuf {
        PathBuf::new()
    }
}

fn cx() -> ToolCx {
    ToolCx {
        session: "main".into(),
        cwd: PathBuf::from("."),
        call_seq: 1,
        host: Arc::new(NoHost),
        cancel: CancellationToken::new(),
    }
}

async fn in_process(opts: mcp_echo::Options) -> (anyhow::Result<McpServer>, JoinHandle<()>) {
    let (client, server) = tokio::io::duplex(1 << 16);
    let (sr, sw) = tokio::io::split(server);
    let task = tokio::spawn(mcp_echo::serve(opts, sr, sw));
    let (cr, cw) = tokio::io::split(client);
    (connect_io("echo", cr, cw).await, task)
}

fn find<'a>(tools: &'a [Arc<dyn Tool>], name: &str) -> &'a Arc<dyn Tool> {
    tools
        .iter()
        .find(|t| t.spec().name == name)
        .unwrap_or_else(|| panic!("no tool {name}"))
}

#[tokio::test]
async fn lists_and_calls_in_process() {
    let (server, _task) = in_process(mcp_echo::Options::default()).await;
    let server = server.unwrap();
    assert_eq!(server.protocol_version(), "2025-06-18");
    assert_eq!(server.server_info()["name"], "mcp_echo");
    let tools = server.tools();
    let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
    assert_eq!(names, ["echo__echo", "echo__add"]);
    let echo = find(&tools, "echo__echo").spec();
    assert_eq!(echo.source, "mcp:echo");
    assert_eq!(echo.input_schema["required"], json!(["text"]));

    let r = find(&tools, "echo__echo")
        .call(cx(), json!({"text": "hi"}))
        .await;
    assert_eq!(r, ToolResult::ok("hi"));
    let r = find(&tools, "echo__add")
        .call(cx(), json!({"a": 2, "b": 3.5}))
        .await;
    assert_eq!(r, ToolResult::ok("5.5"));
}

#[tokio::test]
async fn tool_errors_come_back_as_failed_results() {
    let (server, _task) = in_process(mcp_echo::Options::default()).await;
    let tools = server.unwrap().tools();
    let add = find(&tools, "echo__add");
    let r = add.call(cx(), json!({"a": "two", "b": 3})).await;
    assert!(!r.ok);
    assert!(r.content.contains("needs numbers"), "{}", r.content);
    let r = add.call(cx(), json!("not an object")).await;
    assert!(!r.ok && r.content.contains("JSON object"), "{}", r.content);
}

#[tokio::test]
async fn follows_list_cursors() {
    let opts = mcp_echo::Options {
        page_size: Some(1),
        ..Default::default()
    };
    let (server, _task) = in_process(opts).await;
    let server = server.unwrap();
    assert_eq!(server.tools().len(), 2);
    assert_eq!(server.list_tools().await.unwrap().len(), 2);
}

#[tokio::test]
async fn accepts_an_older_protocol_and_refuses_an_unknown_one() {
    let opts = mcp_echo::Options {
        protocol: Some("2024-11-05".into()),
        ..Default::default()
    };
    let (server, _task) = in_process(opts).await;
    assert_eq!(server.unwrap().protocol_version(), "2024-11-05");

    let opts = mcp_echo::Options {
        protocol: Some("1999-01-01".into()),
        ..Default::default()
    };
    let (server, _task) = in_process(opts).await;
    let err = server
        .err()
        .expect("unknown version is refused")
        .to_string();
    assert!(
        err.contains("1999-01-01") && err.contains("2025-06-18"),
        "{err}"
    );
}

#[tokio::test]
async fn overlapping_calls_are_routed_by_id() {
    let (server, _task) = in_process(mcp_echo::Options::default()).await;
    let tools = server.unwrap().tools();
    let echo = find(&tools, "echo__echo").clone();
    let start = Instant::now();
    let timed = |text: &'static str, delay: u64| {
        let echo = echo.clone();
        async move {
            let r = echo
                .call(cx(), json!({"text": text, "delay_ms": delay}))
                .await;
            (r, start.elapsed())
        }
    };
    let ((slow, slow_at), (fast, fast_at)) = tokio::join!(timed("slow", 300), timed("fast", 0));
    assert_eq!(slow, ToolResult::ok("slow"));
    assert_eq!(fast, ToolResult::ok("fast"));
    assert!(
        fast_at < slow_at,
        "fast {fast_at:?} should beat slow {slow_at:?}"
    );

    let add = find(&tools, "echo__add").clone();
    let calls = (0..32).map(|i| {
        let add = add.clone();
        tokio::spawn(async move { add.call(cx(), json!({"a": i, "b": 1})).await })
    });
    for (i, call) in calls.collect::<Vec<_>>().into_iter().enumerate() {
        assert_eq!(call.await.unwrap(), ToolResult::ok((i + 1).to_string()));
    }
}

#[tokio::test]
async fn cancelling_a_call_returns_promptly() {
    let (server, _task) = in_process(mcp_echo::Options::default()).await;
    let tools = server.unwrap().tools();
    let cx = cx();
    let cancel = cx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let start = Instant::now();
    let r = find(&tools, "echo__echo")
        .call(cx, json!({"text": "x", "delay_ms": 10_000}))
        .await;
    assert!(!r.ok && r.content.contains("cancelled"), "{}", r.content);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_dead_server_fails_calls_in_flight_and_after() {
    let (server, task) = in_process(mcp_echo::Options::default()).await;
    let tools = server.unwrap().tools();
    let echo = find(&tools, "echo__echo").clone();
    let pending = tokio::spawn(async move {
        echo.call(cx(), json!({"text": "x", "delay_ms": 10_000}))
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    task.abort();
    let r = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !r.ok && r.content.contains("'echo' closed the connection"),
        "{}",
        r.content
    );
    let r = find(&tools, "echo__add")
        .call(cx(), json!({"a": 1, "b": 2}))
        .await;
    assert!(
        !r.ok && r.content.contains("closed the connection"),
        "{}",
        r.content
    );
}

/// The example binary, which `cargo test` builds into the profile directory
/// above the test binary.  How deep the test binary sits varies between
/// cargo versions, so look up the tree.
fn echo_binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let name = format!("mcp_echo{}", std::env::consts::EXE_SUFFIX);
    exe.ancestors()
        .map(|dir| dir.join("examples").join(&name))
        .find(|bin| bin.exists())
        .expect(
            "the mcp_echo example is missing; run `cargo build -p thumbs-mcp --example mcp_echo`",
        )
}

fn stdio_config(command: &str, args: &[&str]) -> McpServerConfig {
    McpServerConfig {
        name: "echo".into(),
        command: command.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

#[tokio::test]
async fn spawns_a_stdio_server() {
    let bin = echo_binary();
    let cfg = stdio_config(bin.to_str().unwrap(), &["--page-size", "1"]);
    let server = connect(&cfg).await.unwrap();
    let tools = server.tools();
    assert_eq!(tools.len(), 2);
    let r = find(&tools, "echo__echo")
        .call(cx(), json!({"text": "over a pipe"}))
        .await;
    assert_eq!(r, ToolResult::ok("over a pipe"));
    let r = find(&tools, "echo__add")
        .call(cx(), json!({"a": 40, "b": 2}))
        .await;
    assert_eq!(r, ToolResult::ok("42"));
    assert!(
        server.stderr_tail().contains("mcp_echo: ready"),
        "{:?}",
        server.stderr_tail()
    );
}

#[tokio::test]
async fn a_stdio_server_that_exits_mid_session_says_why() {
    // The shell passes the handshake and the tool list through line by line,
    // then stops, which closes the server's stdin and makes it quit.
    let script = format!(
        "for i in 1 2 3; do IFS= read -r l; printf '%s\\n' \"$l\"; done | {}",
        echo_binary().display()
    );
    let server = connect(&stdio_config("sh", &["-c", &script]))
        .await
        .unwrap();
    let tools = server.tools();
    let r = find(&tools, "echo__echo")
        .call(cx(), json!({"text": "anyone?"}))
        .await;
    assert!(!r.ok, "{}", r.content);
    assert!(
        r.content.contains("MCP server 'echo' exited"),
        "{}",
        r.content
    );
    assert!(r.content.contains("mcp_echo: ready"), "{}", r.content);
}

#[tokio::test]
async fn a_server_that_dies_at_start_says_why() {
    let cfg = stdio_config("sh", &["-c", "echo 'missing API key' >&2; exit 3"]);
    let err = connect(&cfg)
        .await
        .err()
        .expect("connect fails")
        .to_string();
    assert!(err.contains("missing API key"), "{err}");
    assert!(err.contains('3') && err.contains("exited"), "{err}");
    assert!(err.contains("runs on its own"), "{err}");
}

#[tokio::test]
async fn a_missing_command_says_to_check_path() {
    let err = connect(&stdio_config("thumbs-no-such-mcp-server", &[]))
        .await
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("PATH"), "{err:#}");
}

/// A minimal Streamable HTTP endpoint in front of `mcp_echo`'s handler.  It
/// answers in SSE when `sse` is set, and checks the session and protocol
/// headers come back on every message after `initialize`.
async fn http_server(sse: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(handle_http(sock, sse));
        }
    });
    url
}

async fn handle_http(sock: tokio::net::TcpStream, sse: bool) {
    let (r, mut w) = sock.into_split();
    let mut r = BufReader::new(r);
    loop {
        let mut head = Vec::new();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            head.push(line.trim_end().to_ascii_lowercase());
        }
        let header = |name: &str| {
            head.iter()
                .find_map(|h| h.strip_prefix(&format!("{name}: ")).map(str::to_string))
        };
        let len: usize = header("content-length")
            .and_then(|l| l.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).await.unwrap();
        if head[0].starts_with("delete") {
            w.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            continue;
        }
        let msg: Value = serde_json::from_slice(&body).unwrap();
        let method = msg["method"].as_str().unwrap_or_default().to_string();
        if method != "initialize" {
            let ok = header("mcp-session-id").as_deref() == Some("s-1")
                && header("mcp-protocol-version").as_deref() == Some("2025-06-18");
            if !ok {
                w.write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 7\r\n\r\nheaders")
                    .await
                    .unwrap();
                continue;
            }
        }
        let Some(id) = msg.get("id").cloned() else {
            w.write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            continue;
        };
        let reply = match mcp_echo::answer(&Default::default(), &method, &msg["params"]).await {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        };
        let (kind, payload) = if sse {
            let ping = json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"});
            (
                "text/event-stream",
                format!(
                    ": hello\n\nevent: message\ndata: {ping}\n\nevent: message\ndata: {reply}\n\n"
                ),
            )
        } else {
            ("application/json", reply.to_string())
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\nmcp-session-id: s-1\r\ncontent-length: {}\r\n\r\n{payload}",
            payload.len()
        );
        w.write_all(resp.as_bytes()).await.unwrap();
    }
}

#[tokio::test]
async fn speaks_streamable_http_with_json_and_sse() {
    for sse in [false, true] {
        let url = http_server(sse).await;
        let cfg = McpServerConfig {
            name: "web".into(),
            url: Some(url),
            ..Default::default()
        };
        let server = connect(&cfg).await.unwrap();
        let tools = server.tools();
        assert_eq!(tools.len(), 2, "sse={sse}");
        let r = find(&tools, "web__echo")
            .call(cx(), json!({"text": "via http"}))
            .await;
        assert_eq!(r, ToolResult::ok("via http"), "sse={sse}");
        let r = find(&tools, "web__add").call(cx(), json!({"a": 1})).await;
        assert!(!r.ok, "sse={sse}");
    }
}

#[tokio::test]
async fn an_unreachable_http_server_says_so() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    drop(listener);
    let cfg = McpServerConfig {
        name: "web".into(),
        url: Some(url),
        ..Default::default()
    };
    let err = connect(&cfg).await.err().unwrap().to_string();
    assert!(err.contains("unreachable"), "{err}");
}
