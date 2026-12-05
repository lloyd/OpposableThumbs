//! The Anthropic Messages API, streaming, so OT can point at a gateway in front
//! of it.  Responses are folded into the same `ChatResponse` the OpenAI client
//! returns, with OpenAI's finish vocabulary, so the loop sees one shape.

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::bail;
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use thumbs_core::{ChatMessage, ChatRequest, ChatResponse, Model, Role, ToolCall, Usage};

use crate::{ModelSettings, api_key, http};

const VERSION: &str = "2023-06-01";
/// The API requires `max_tokens`, and this is enough for a long tool call.
const DEFAULT_MAX_TOKENS: u32 = 8192;

pub struct AnthropicModel {
    client: Client,
    base_url: String,
    url: String,
    model: String,
    temperature: Option<f32>,
    max_tokens: u32,
    headers: HeaderMap,
}

impl AnthropicModel {
    /// `bearer` sends the key as `Authorization: Bearer` instead of `x-api-key`.
    pub fn new(s: &ModelSettings, bearer: bool) -> anyhow::Result<Self> {
        let base_url = s.base_url.trim_end_matches('/').to_string();
        let url = match base_url.strip_suffix("/v1") {
            Some(_) => format!("{base_url}/messages"),
            None => format!("{base_url}/v1/messages"),
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static(VERSION),
        );
        if let Some(key) = api_key(s)? {
            if bearer {
                headers.insert(AUTHORIZATION, http::secret(&format!("Bearer {key}"))?);
            } else {
                headers.insert(HeaderName::from_static("x-api-key"), http::secret(&key)?);
            }
        }
        headers.extend(http::headers(&s.headers)?);
        Ok(AnthropicModel {
            client: http::client()?,
            url,
            base_url,
            model: s.model.clone(),
            temperature: s.temperature,
            max_tokens: s.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            headers,
        })
    }

    fn body(&self, req: &ChatRequest) -> Value {
        let system: Vec<&str> = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.content.as_str())
            .collect();
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "stream": true,
            "messages": messages(&req.messages),
        });
        // Breakpoints on the system prompt and the newest message cache the
        // fixed prefix and the conversation so far (rule 11).
        if !system.is_empty() {
            body["system"] = json!([{"type": "text", "text": system.join("\n\n"), "cache_control": {"type": "ephemeral"}}]);
        }
        if let Some(block) = body["messages"]
            .as_array_mut()
            .and_then(|m| m.last_mut())
            .and_then(|m| m["content"].as_array_mut())
            .and_then(|c| c.last_mut())
        {
            block["cache_control"] = json!({"type": "ephemeral"});
        }
        if !req.tools.is_empty() {
            body["tools"] = req
                .tools
                .iter()
                .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema}))
                .collect();
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        body
    }
}

/// Maps the conversation to content blocks.  The API wants user and assistant
/// turns to alternate, and tool results ride in a user turn, so consecutive
/// messages that land on the same side are merged.
fn messages(msgs: &[ChatMessage]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in msgs {
        let (role, blocks) = match m.role {
            Role::System => continue,
            Role::User => (
                "user",
                text_block(&m.content).into_iter().collect::<Vec<_>>(),
            ),
            Role::Tool => (
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                    "content": m.content,
                })],
            ),
            Role::Assistant => {
                let mut b: Vec<Value> = text_block(&m.content).into_iter().collect();
                b.extend(m.tool_calls.iter().map(|c| {
                    let input = serde_json::from_str::<Value>(&c.arguments)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    json!({"type": "tool_use", "id": c.id, "name": c.name, "input": input})
                }));
                ("assistant", b)
            }
        };
        if blocks.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last["role"] == role => {
                if let Some(c) = last["content"].as_array_mut() {
                    c.extend(blocks);
                }
            }
            _ => out.push(json!({"role": role, "content": blocks})),
        }
    }
    out
}

fn text_block(text: &str) -> Option<Value> {
    (!text.is_empty()).then(|| json!({"type": "text", "text": text}))
}

enum Block {
    Text,
    Thinking,
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
    Other,
}

/// Folds Messages API stream events into one response.
#[derive(Default)]
pub(crate) struct Stream {
    pub text: String,
    pub reasoning_chars: usize,
    blocks: BTreeMap<u64, Block>,
    pub usage: Usage,
    pub finish: String,
    pub done: bool,
}

impl Stream {
    /// Applies one event's JSON.  Returns whether it carried a token.
    pub fn feed(
        &mut self,
        data: &str,
        on_delta: &mut (dyn FnMut(&str) + Send + '_),
    ) -> anyhow::Result<bool> {
        let v: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(e) => bail!("the server streamed something that isn't JSON ({e}): {data}"),
        };
        let index = v.get("index").and_then(Value::as_u64).unwrap_or(0);
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(u) = v.pointer("/message/usage") {
                    self.usage_from(u);
                }
            }
            "content_block_start" => {
                let cb = &v["content_block"];
                let s = |k: &str| cb.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let block = match cb.get("type").and_then(Value::as_str) {
                    Some("text") => Block::Text,
                    Some("thinking") | Some("redacted_thinking") => Block::Thinking,
                    Some("tool_use") => Block::ToolUse {
                        id: s("id"),
                        name: s("name"),
                        json: String::new(),
                    },
                    _ => Block::Other,
                };
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let d = &v["delta"];
                let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("");
                match (s("type"), self.blocks.get_mut(&index)) {
                    ("text_delta", _) if !s("text").is_empty() => {
                        on_delta(s("text"));
                        self.text.push_str(s("text"));
                        return Ok(true);
                    }
                    ("input_json_delta", Some(Block::ToolUse { json, .. })) => {
                        json.push_str(s("partial_json"));
                        return Ok(true);
                    }
                    ("thinking_delta", _) => {
                        self.reasoning_chars += s("thinking").len();
                        return Ok(true);
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(r) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.finish = finish(r);
                }
                if let Some(u) = v.get("usage") {
                    self.usage_from(u);
                }
            }
            "message_stop" => self.done = true,
            "error" => {
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or(data);
                bail!("the model server reported an error mid-stream: {msg}");
            }
            _ => {}
        }
        Ok(false)
    }

    /// Anthropic counts cache reads and writes apart from `input_tokens`.  OT's
    /// `prompt` is the whole prompt with `cached` inside it, as OpenAI counts.
    fn usage_from(&mut self, u: &Value) {
        let n = |k: &str| u.get(k).and_then(Value::as_u64);
        if n("input_tokens").is_some() || n("cache_read_input_tokens").is_some() {
            let read = n("cache_read_input_tokens").unwrap_or(0);
            let write = n("cache_creation_input_tokens").unwrap_or(0);
            self.usage.prompt = n("input_tokens").unwrap_or(0) + read + write;
            self.usage.cached = read;
        }
        if let Some(out) = n("output_tokens") {
            self.usage.completion = out;
        }
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.blocks
            .values()
            .filter_map(|b| match b {
                Block::ToolUse { id, name, json } => Some(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: if json.is_empty() {
                        "{}".into()
                    } else {
                        json.clone()
                    },
                }),
                Block::Text | Block::Thinking | Block::Other => None,
            })
            .collect()
    }

    pub fn into_response(self, ttft_ms: u64) -> ChatResponse {
        ChatResponse {
            tool_calls: self.tool_calls(),
            text: self.text,
            usage: self.usage,
            finish: self.finish,
            ttft_ms,
        }
    }
}

fn finish(stop_reason: &str) -> String {
    match stop_reason {
        "end_turn" | "stop_sequence" => "stop",
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        other => other,
    }
    .to_string()
}

#[async_trait]
impl Model for AnthropicModel {
    fn name(&self) -> String {
        self.model.clone()
    }

    async fn complete(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse> {
        let body = self.body(req);
        let started = Instant::now();
        let resp = http::post(
            &self.client,
            &self.url,
            &self.headers,
            &body,
            &self.base_url,
        )
        .await?;
        let mut ttft = None;
        let mut s = Stream::default();
        http::read_sse(resp, &self.url, |ev| {
            if s.feed(&ev.data, on_delta)? && ttft.is_none() {
                ttft = Some(started.elapsed().as_millis() as u64);
            }
            Ok(s.done)
        })
        .await?;
        if !s.done && s.finish.is_empty() {
            bail!(
                "the stream from {} ended before the model finished: the server may have dropped the connection",
                self.url
            );
        }
        Ok(s.into_response(ttft.unwrap_or(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thumbs_proto::ToolSpec;

    #[test]
    fn stream_folds_text_tool_use_thinking_and_usage() {
        let mut s = Stream::default();
        let mut seen = String::new();
        let mut on = |t: &str| seen.push_str(t);
        for e in [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":5,"output_tokens":1}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Reading."}}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu1","name":"read","input":{}}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.rs\"}"}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":22}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            s.feed(e, &mut on).unwrap();
        }
        assert_eq!(seen, "Reading.");
        assert_eq!(s.text, "Reading.");
        assert_eq!(s.reasoning_chars, 3);
        assert_eq!(
            s.usage,
            Usage {
                prompt: 105,
                completion: 22,
                cached: 90
            }
        );
        assert_eq!(s.finish, "tool_calls");
        assert!(s.done);
        assert_eq!(
            s.tool_calls(),
            vec![ToolCall {
                id: "tu1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a.rs"}"#.into()
            }]
        );
    }

    #[test]
    fn stream_error_is_reported() {
        let mut s = Stream::default();
        let mut on = |_: &str| {};
        let e = s.feed(
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            &mut on,
        );
        assert!(e.unwrap_err().to_string().contains("Overloaded"));
    }

    #[test]
    fn request_merges_tool_results_and_lifts_system() {
        let m = AnthropicModel::new(
            &ModelSettings {
                kind: "anthropic".into(),
                base_url: "https://gw.example/".into(),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(m.url, "https://gw.example/v1/messages");
        let calls = vec![
            ToolCall {
                id: "a".into(),
                name: "read".into(),
                arguments: r#"{"path":"x"}"#.into(),
            },
            ToolCall {
                id: "b".into(),
                name: "bash".into(),
                arguments: "not json".into(),
            },
        ];
        let req = ChatRequest {
            messages: vec![
                ChatMessage::new(Role::System, "sys"),
                ChatMessage::new(Role::User, "go"),
                ChatMessage {
                    tool_calls: calls,
                    ..ChatMessage::new(Role::Assistant, "ok")
                },
                ChatMessage {
                    tool_call_id: Some("a".into()),
                    ..ChatMessage::new(Role::Tool, "x body")
                },
                ChatMessage {
                    tool_call_id: Some("b".into()),
                    ..ChatMessage::new(Role::Tool, "done")
                },
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read".into(),
                input_schema: json!({"type": "object"}),
                version: 1,
                source: String::new(),
                domains: vec![],
                chest: None,
            }],
        };
        let b = m.body(&req);
        assert_eq!(b["system"][0]["text"], "sys");
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["content"][1]["input"], json!({"path": "x"}));
        assert_eq!(msgs[1]["content"][2]["input"], json!({}));
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[2]["content"][1]["tool_use_id"], "b");
        assert_eq!(msgs[2]["content"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["tools"][0]["input_schema"], json!({"type": "object"}));
        assert_eq!(b["max_tokens"], DEFAULT_MAX_TOKENS);
    }
}
