//! Against the local reference server.  Ignored by default because it needs
//! llama-server on 127.0.0.1:8080: `cargo test -p thumbs-model -- --ignored`.

use std::time::Instant;

use serde_json::json;
use thumbs_core::{ChatMessage, ChatRequest, Role};
use thumbs_model::{ModelSettings, from_settings};
use thumbs_proto::ToolSpec;

/// The tool takes integers because gemma-4-e4b writes string arguments
/// unquoted, which llama-server's streaming tool-call parser rejects
/// mid-stream.  That is the server's bug, and this test is about the client.
#[tokio::test]
#[ignore = "needs llama-server at http://127.0.0.1:8080/v1"]
async fn local_model_calls_a_tool() {
    let model = from_settings(&ModelSettings {
        base_url: "http://127.0.0.1:8080/v1".into(),
        model: "gemma-4-e4b".into(),
        temperature: Some(0.0),
        max_tokens: Some(512),
        ..Default::default()
    })
    .unwrap();
    let req = ChatRequest {
        messages: vec![
            ChatMessage::new(Role::System, "You are an agent. Use tools to act."),
            ChatMessage::new(Role::User, "What is 17 + 25? Use the add tool."),
        ],
        tools: vec![ToolSpec {
            name: "add".into(),
            description: "Add two integers.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}},
                "required": ["a", "b"],
            }),
            version: 1,
            source: "builtin".into(),
            domains: vec![],
            chest: None,
            keywords: String::new(),
        }],
    };
    let t = Instant::now();
    let resp = model.complete(&req, &mut |_: &str| {}).await.unwrap();
    println!(
        "live: {} ms, ttft {} ms, usage {:?}, finish {}, calls {:?}",
        t.elapsed().as_millis(),
        resp.ttft_ms,
        resp.usage,
        resp.finish,
        resp.tool_calls
    );
    let call = resp.tool_calls.first().expect("the model should call add");
    assert_eq!(call.name, "add");
    let args: serde_json::Value = serde_json::from_str(&call.arguments).unwrap();
    assert_eq!(
        args["a"].as_i64().unwrap() + args["b"].as_i64().unwrap(),
        42
    );
    assert_eq!(resp.finish, "tool_calls");
    assert!(resp.usage.prompt > 0 && resp.usage.completion > 0);
}

/// Any endpoint, from env vars, so a gateway's URL and credentials stay on the
/// machine that uses them.  Set THUMBS_LIVE_BASE_URL, THUMBS_LIVE_MODEL and
/// optionally THUMBS_LIVE_KIND (default anthropic), THUMBS_LIVE_KEY_CMD,
/// THUMBS_LIVE_KEY_ENV and THUMBS_LIVE_PROXY, then
/// `cargo test -p thumbs-model --test live configured -- --ignored --nocapture`.
///
/// Two calls share a long system prompt, so the second one has to read it
/// from the prompt cache (rule 11), and its tool takes strings, which is what
/// the local model gets wrong.
#[tokio::test]
#[ignore = "needs THUMBS_LIVE_BASE_URL and THUMBS_LIVE_MODEL"]
async fn configured_model_calls_a_tool_and_hits_the_cache() {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let settings = ModelSettings {
        kind: env("THUMBS_LIVE_KIND").unwrap_or_else(|| "anthropic".into()),
        base_url: env("THUMBS_LIVE_BASE_URL").expect("set THUMBS_LIVE_BASE_URL"),
        model: env("THUMBS_LIVE_MODEL").expect("set THUMBS_LIVE_MODEL"),
        api_key_cmd: env("THUMBS_LIVE_KEY_CMD"),
        api_key_env: env("THUMBS_LIVE_KEY_ENV"),
        proxy: env("THUMBS_LIVE_PROXY"),
        max_tokens: Some(512),
        ..Default::default()
    };
    let t = Instant::now();
    let model = from_settings(&settings).unwrap();
    println!("live: model built in {} ms", t.elapsed().as_millis());

    // Long enough to clear every Claude model's minimum cacheable prefix.
    let rules: String = (1..=200)
        .map(|i| format!("House rule {i}: a note's title names its subject in plain words, and rule {i} is kept.\n"))
        .collect();
    let system = format!("You are an agent. Use tools to act.\n\n{rules}");
    let mut messages = vec![
        ChatMessage::new(Role::System, system),
        ChatMessage::new(
            Role::User,
            "Save a note titled \"groceries\" whose body is \"eggs, milk\". Use the save_note tool.",
        ),
    ];
    let tools = vec![ToolSpec {
        name: "save_note".into(),
        description: "Save a note.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {"title": {"type": "string"}, "body": {"type": "string"}},
            "required": ["title", "body"],
        }),
        version: 1,
        source: "builtin".into(),
        domains: vec![],
        chest: None,
        keywords: String::new(),
    }];

    let t = Instant::now();
    let first = model
        .complete(
            &ChatRequest {
                messages: messages.clone(),
                tools: tools.clone(),
            },
            &mut |_: &str| {},
        )
        .await
        .unwrap();
    println!(
        "live call 1: {} ms, ttft {} ms, usage {:?}, finish {}, calls {:?}",
        t.elapsed().as_millis(),
        first.ttft_ms,
        first.usage,
        first.finish,
        first.tool_calls
    );
    let call = first
        .tool_calls
        .first()
        .expect("the model should call save_note");
    assert_eq!(call.name, "save_note");
    let args: serde_json::Value = serde_json::from_str(&call.arguments).unwrap();
    assert_eq!(args["title"], "groceries");
    assert!(args["body"].as_str().unwrap().contains("milk"));
    assert_eq!(first.finish, "tool_calls");

    messages.push(ChatMessage {
        tool_calls: first.tool_calls.clone(),
        ..ChatMessage::new(Role::Assistant, first.text.clone())
    });
    messages.push(ChatMessage {
        tool_call_id: Some(call.id.clone()),
        ..ChatMessage::new(Role::Tool, "saved")
    });
    let t = Instant::now();
    let mut streamed = String::new();
    let second = model
        .complete(&ChatRequest { messages, tools }, &mut |d: &str| {
            streamed.push_str(d)
        })
        .await
        .unwrap();
    println!(
        "live call 2: {} ms, ttft {} ms, usage {:?}, finish {}, text {:?}",
        t.elapsed().as_millis(),
        second.ttft_ms,
        second.usage,
        second.finish,
        second.text
    );
    assert_eq!(second.finish, "stop");
    assert!(!second.text.is_empty());
    assert_eq!(streamed, second.text);
    assert!(
        second.usage.cached > 0,
        "the second call should read the shared prefix from cache: {:?}",
        second.usage
    );
}
