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
