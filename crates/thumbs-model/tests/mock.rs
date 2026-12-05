//! Both clients against a real socket: a tokio listener that answers each
//! connection with a canned HTTP response and keeps what it was sent.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use thumbs_core::{ChatMessage, ChatRequest, Role, Usage};
use thumbs_model::{ModelSettings, from_settings};
use thumbs_proto::ToolSpec;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Seen {
    head: String,
    body: Value,
}

/// Serves `responses` in order, one per connection, and returns the base URL
/// and the requests it received.
async fn serve(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for resp in responses {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req = read_request(&mut sock).await;
            log.lock().unwrap().push(req);
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.shutdown().await.unwrap();
        }
    });
    (format!("http://{addr}"), seen)
}

async fn read_request(sock: &mut TcpStream) -> Seen {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = sock.read(&mut chunk).await.unwrap();
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let len: usize = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while buf.len() < end + 4 + len {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap_or(Value::Null);
            return Seen { head, body };
        }
    }
}

fn sse(events: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (name, data) in events {
        if !name.is_empty() {
            body.push_str(&format!("event: {name}\n"));
        }
        body.push_str(&format!("data: {data}\n\n"));
    }
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn request() -> ChatRequest {
    ChatRequest {
        messages: vec![
            ChatMessage::new(Role::System, "be brief"),
            ChatMessage::new(Role::User, "read a.rs"),
        ],
        tools: vec![ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            version: 1,
            source: "builtin".into(),
            domains: vec![],
            chest: None,
        }],
    }
}

#[tokio::test]
async fn openai_streams_text_and_tool_call_with_auth() {
    let (base, seen) = serve(vec![sse(&[
        ("", r#"{"choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"plan"}}]}"#),
        ("", r#"{"choices":[{"index":0,"delta":{"content":"On it."}}]}"#),
        ("", r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"path\""}}]}}]}"#),
        ("", r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"a.rs\"}"}}]}}]}"#),
        ("", r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        ("", r#"{"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":24}}}"#),
        ("", "[DONE]"),
    ])])
    .await;
    // SAFETY: this test binary sets the variable once, before any thread reads it.
    unsafe { std::env::set_var("THUMBS_MODEL_TEST_KEY", "sk-test") };
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("x-team".to_string(), "thumbs".to_string());
    let model = from_settings(&ModelSettings {
        kind: "openai".into(),
        base_url: format!("{base}/v1/"),
        model: "m".into(),
        api_key_env: Some("THUMBS_MODEL_TEST_KEY".into()),
        headers,
        ..Default::default()
    })
    .unwrap();
    let mut deltas = Vec::new();
    let resp = model
        .complete(&request(), &mut |t: &str| deltas.push(t.to_string()))
        .await
        .unwrap();
    assert_eq!(resp.text, "On it.");
    assert_eq!(deltas, vec!["On it."]);
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].name, "read");
    assert_eq!(resp.tool_calls[0].arguments, r#"{"path":"a.rs"}"#);
    assert_eq!(
        resp.usage,
        Usage {
            prompt: 30,
            completion: 9,
            cached: 24
        }
    );
    assert_eq!(resp.finish, "tool_calls");

    let seen = seen.lock().unwrap();
    let head = seen[0].head.to_ascii_lowercase();
    assert!(head.starts_with("post /v1/chat/completions "), "{head}");
    assert!(head.contains("authorization: bearer sk-test"));
    assert!(head.contains("x-team: thumbs"));
    assert_eq!(seen[0].body["stream"], true);
    assert_eq!(seen[0].body["tools"][0]["function"]["name"], "read");
}

#[tokio::test]
async fn openai_retries_503_then_succeeds() {
    let (base, seen) = serve(vec![
        "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 7\r\nconnection: close\r\n\r\nloading"
            .into(),
        sse(&[
            (
                "",
                r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            ),
            ("", "[DONE]"),
        ]),
    ])
    .await;
    let model = from_settings(&ModelSettings {
        base_url: base,
        ..Default::default()
    })
    .unwrap();
    let resp = model.complete(&request(), &mut |_: &str| {}).await.unwrap();
    assert_eq!(resp.text, "hi");
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn openai_client_error_is_actionable_and_not_retried() {
    let (base, seen) = serve(vec![
        "HTTP/1.1 404 Not Found\r\ncontent-length: 9\r\nconnection: close\r\n\r\nno route!".into(),
    ])
    .await;
    let model = from_settings(&ModelSettings {
        base_url: base,
        ..Default::default()
    })
    .unwrap();
    let err = model
        .complete(&request(), &mut |_: &str| {})
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("404") && err.contains("no route!") && err.contains("base_url"),
        "{err}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn openai_truncated_stream_is_an_error() {
    let (base, _) = serve(vec![sse(&[(
        "",
        r#"{"choices":[{"delta":{"content":"half"}}]}"#,
    )])])
    .await;
    let model = from_settings(&ModelSettings {
        base_url: base,
        ..Default::default()
    })
    .unwrap();
    let err = model
        .complete(&request(), &mut |_: &str| {})
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("ended before the model finished"), "{err}");
}

#[tokio::test]
async fn unreachable_server_says_check_it_is_running() {
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let base = format!("http://127.0.0.1:{port}/v1");
    let model = from_settings(&ModelSettings {
        base_url: base.clone(),
        ..Default::default()
    })
    .unwrap();
    let err = model
        .complete(&request(), &mut |_: &str| {})
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!("is the server running at {base}?")),
        "{err}"
    );
}

#[tokio::test]
async fn anthropic_streams_tool_use_with_cache_usage() {
    let (base, seen) = serve(vec![sse(&[
        ("message_start", r#"{"type":"message_start","message":{"id":"m1","usage":{"input_tokens":4,"cache_read_input_tokens":40,"output_tokens":1}}}"#),
        ("ping", r#"{"type":"ping"}"#),
        ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Sure."}}"#),
        ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
        ("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu1","name":"read","input":{}}}"#),
        ("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a.rs\"}"}}"#),
        ("content_block_stop", r#"{"type":"content_block_stop","index":1}"#),
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}"#),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ])])
    .await;
    // SAFETY: this test binary sets the variable once, before any thread reads it.
    unsafe { std::env::set_var("THUMBS_MODEL_TEST_ANTHROPIC_KEY", "ak-test") };
    let model = from_settings(&ModelSettings {
        kind: "anthropic".into(),
        base_url: base,
        model: "claude-test".into(),
        api_key_env: Some("THUMBS_MODEL_TEST_ANTHROPIC_KEY".into()),
        ..Default::default()
    })
    .unwrap();
    let mut deltas = String::new();
    let resp = model
        .complete(&request(), &mut |t: &str| deltas.push_str(t))
        .await
        .unwrap();
    assert_eq!(resp.text, "Sure.");
    assert_eq!(deltas, "Sure.");
    assert_eq!(resp.tool_calls[0].id, "tu1");
    assert_eq!(resp.tool_calls[0].arguments, r#"{"path":"a.rs"}"#);
    assert_eq!(
        resp.usage,
        Usage {
            prompt: 44,
            completion: 12,
            cached: 40
        }
    );
    assert_eq!(resp.finish, "tool_calls");

    let seen = seen.lock().unwrap();
    let head = seen[0].head.to_ascii_lowercase();
    assert!(head.starts_with("post /v1/messages "), "{head}");
    assert!(head.contains("x-api-key: ak-test"));
    assert!(head.contains("anthropic-version: 2023-06-01"));
    assert_eq!(seen[0].body["system"][0]["text"], "be brief");
    assert_eq!(seen[0].body["tools"][0]["name"], "read");
}

#[tokio::test]
async fn missing_key_env_fails_at_startup() {
    let err = from_settings(&ModelSettings {
        api_key_env: Some("THUMBS_MODEL_TEST_NEVER_SET".into()),
        ..Default::default()
    })
    .err()
    .unwrap()
    .to_string();
    assert!(err.contains("$THUMBS_MODEL_TEST_NEVER_SET"), "{err}");
    let err = from_settings(&ModelSettings {
        kind: "gpt".into(),
        ..Default::default()
    })
    .err()
    .unwrap()
    .to_string();
    assert!(err.contains("unknown model kind"));
}
