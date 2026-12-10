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
            keywords: String::new(),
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
    assert_eq!(resp.reasoning, "plan");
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

/// The shape a gateway behind a forward proxy needs: the key from a helper
/// command, extra headers, and every request sent through the proxy, which
/// sees the absolute URL of a host it alone can reach.
#[tokio::test]
async fn anthropic_through_a_proxy_with_key_from_a_command() {
    let (proxy, seen) = serve(vec![sse(&[
        ("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":3,"output_tokens":1}}}"#),
        ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#),
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ])])
    .await;
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("x-gateway-app".to_string(), "thumbs".to_string());
    let model = from_settings(&ModelSettings {
        kind: "anthropic".into(),
        base_url: "http://gateway.invalid".into(),
        model: "claude-test".into(),
        api_key_cmd: Some("echo ak-from-cmd".into()),
        proxy: Some(proxy),
        headers,
        ..Default::default()
    })
    .unwrap();
    let resp = model.complete(&request(), &mut |_: &str| {}).await.unwrap();
    assert_eq!(resp.text, "hi");
    assert_eq!(resp.finish, "stop");

    let seen = seen.lock().unwrap();
    let head = seen[0].head.to_ascii_lowercase();
    assert!(
        head.starts_with("post http://gateway.invalid/v1/messages "),
        "{head}"
    );
    assert!(head.contains("x-api-key: ak-from-cmd"), "{head}");
    assert!(head.contains("x-gateway-app: thumbs"), "{head}");
}

#[tokio::test]
async fn failing_key_command_fails_at_startup() {
    let err = from_settings(&ModelSettings {
        kind: "anthropic".into(),
        api_key_cmd: Some("echo 'no credentials' >&2; exit 1".into()),
        ..Default::default()
    })
    .err()
    .unwrap()
    .to_string();
    assert!(
        err.contains("api_key_cmd") && err.contains("no credentials"),
        "{err}"
    );
}

/// A Claude 5.5 turn that thinks (text omitted, signature kept) and calls a
/// tool, then the next request: it carries the thinking back.  When the
/// server refuses that, the client retries once without it and stops
/// replaying for the session.
#[tokio::test]
async fn anthropic_replays_thinking_and_drops_it_when_refused() {
    let thought = sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":4}}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-a"}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu1","name":"read","input":{}}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a.rs\"}"}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    let done = sse(&[
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done."}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    let refusal = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation."}}"#;
    let refused = format!(
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{refusal}",
        refusal.len()
    );
    let (base, seen) = serve(vec![
        thought.clone(),
        done.clone(),
        thought,
        refused,
        done.clone(),
        done,
    ])
    .await;
    let model = from_settings(&ModelSettings {
        kind: "anthropic".into(),
        base_url: base,
        model: "claude-test".into(),
        ..Default::default()
    })
    .unwrap();

    let mut convo = request();
    let step = async |convo: &mut ChatRequest| {
        let resp = model.complete(convo, &mut |_: &str| {}).await.unwrap();
        convo.messages.push(ChatMessage {
            tool_calls: resp.tool_calls.clone(),
            ..ChatMessage::new(Role::Assistant, resp.text.clone())
        });
        for c in &resp.tool_calls {
            convo.messages.push(ChatMessage {
                tool_call_id: Some(c.id.clone()),
                ..ChatMessage::new(Role::Tool, "fn main() {}")
            });
        }
        resp
    };
    step(&mut convo).await;
    assert_eq!(step(&mut convo).await.text, "Done.");
    convo.messages.push(ChatMessage::new(Role::User, "again"));
    step(&mut convo).await;
    assert_eq!(step(&mut convo).await.text, "Done.");
    convo
        .messages
        .push(ChatMessage::new(Role::User, "once more"));
    step(&mut convo).await;

    let seen = seen.lock().unwrap();
    let assistant = |i: usize, turn: usize| seen[i].body["messages"][turn]["content"].clone();
    assert_eq!(
        assistant(1, 1),
        json!([
            {"type": "thinking", "thinking": "", "signature": "sig-a"},
            {"type": "tool_use", "id": "tu1", "name": "read", "input": {"path": "a.rs"}},
        ])
    );
    assert_eq!(
        seen[3].body["messages"][5]["content"][0]["type"],
        "thinking"
    );
    assert_eq!(assistant(4, 1)[0]["type"], "tool_use");
    assert_eq!(assistant(4, 5)[0]["type"], "tool_use");
    assert_eq!(assistant(5, 1)[0]["type"], "tool_use");
}

#[tokio::test]
async fn anthropic_resumes_a_paused_search_turn_and_sends_its_blocks_back() {
    let (base, seen) = serve(vec![
        sse(&[
            ("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":5}}}"#),
            ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srv1","name":"web_search","input":{}}}"#),
            ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"teamworks api\"}"}}"#),
            ("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"srv1","content":[{"type":"web_search_result","url":"https://example.com/docs","title":"Docs","encrypted_content":"enc"}]}}"#),
            ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"pause_turn"},"usage":{"output_tokens":3}}"#),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ]),
        sse(&[
            ("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":7}}}"#),
            ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
            ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"No public API."}}"#),
            ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{"type":"web_search_result_location","url":"https://example.com/docs","cited_text":"x","encrypted_index":"i"}}}"#),
            ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ]),
    ])
    .await;
    // SAFETY: set once, before any thread reads it.
    unsafe { std::env::set_var("THUMBS_MODEL_TEST_SEARCH_KEY", "ak-test") };
    let model = from_settings(&ModelSettings {
        kind: "anthropic".into(),
        base_url: base,
        model: "claude-test".into(),
        api_key_env: Some("THUMBS_MODEL_TEST_SEARCH_KEY".into()),
        server_tools: vec!["web_search".into(), "web_fetch".into()],
        ..Default::default()
    })
    .unwrap();
    let resp = model.complete(&request(), &mut |_: &str| {}).await.unwrap();
    assert_eq!(resp.text, "No public API.");
    assert_eq!(resp.finish, "stop");
    assert_eq!(resp.usage.prompt, 12);
    assert!(resp.tool_calls.is_empty());

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let tools = &seen[0].body["tools"];
    assert_eq!(tools[0]["type"], "web_search_20260318");
    assert_eq!(tools[1]["type"], "web_fetch_20260318");
    assert_eq!(tools[2]["name"], "read");
    assert!(tools[1].get("cache_control").is_none());
    assert_eq!(tools[2]["cache_control"]["type"], "ephemeral");
    // The resume carries the paused turn back as it came.
    let msgs = seen[1].body["messages"].as_array().unwrap();
    let last = msgs.last().unwrap();
    assert_eq!(last["role"], "assistant");
    assert_eq!(last["content"][0]["type"], "server_tool_use");
    assert_eq!(last["content"][0]["input"]["query"], "teamworks api");
    assert_eq!(last["content"][1]["type"], "web_search_tool_result");
    assert_eq!(last["content"][1]["content"][0]["encrypted_content"], "enc");
}
