//! The Anthropic Messages API, streaming, so OT can point at a gateway in front
//! of it.  Responses are folded into the same `ChatResponse` the OpenAI client
//! returns, with OpenAI's finish vocabulary, so the loop sees one shape.
//!
//! Newer Claude models think before they answer, and want each assistant turn
//! sent back with its thinking blocks, signatures and all, in the order they
//! came.  The loop's `ChatMessage` has no room for them, so the client keeps
//! every response's blocks by its place in the conversation and puts them
//! back when that turn is sent again.
//!
//! Server tools (web search and fetch) run inside the model's turn: their
//! calls and results are blocks of the response, kept and sent back like
//! thinking, and a turn the API pauses mid-search is resumed here, so the
//! loop sees one finished turn.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::bail;
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use thumbs_core::{ChatMessage, ChatRequest, ChatResponse, Model, Role, ToolCall, Usage};

use crate::{ModelSettings, api_key, http};

const VERSION: &str = "2023-06-01";
/// The API requires `max_tokens`, and thinking spends from the same budget
/// as the answer, so this leaves room to think and then write a whole file.
/// Every Claude model from the 4 family on takes at least this much.
const DEFAULT_MAX_TOKENS: u32 = 32000;
/// How many times one turn is resumed after the API pauses it.
const MAX_RESUMES: usize = 8;

/// One assistant turn as the API sent it, kept so it can go back verbatim.
struct Turn {
    text: String,
    ids: Vec<String>,
    content: Vec<Value>,
}

pub struct AnthropicModel {
    client: Client,
    base_url: String,
    url: String,
    model: String,
    temperature: Option<f32>,
    max_tokens: u32,
    effort: Option<String>,
    server_tools: Vec<Value>,
    headers: HeaderMap,
    /// Turns that carried thinking, by their index in the conversation.  A
    /// session's history only grows (rule 11), so an index names one turn.
    turns: Mutex<HashMap<usize, Turn>>,
    /// Cleared after the server refuses replayed thinking once, so a session
    /// whose history it won't accept doesn't pay for the refusal every step.
    replay: AtomicBool,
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
            client: http::client(s.proxy.as_deref())?,
            url,
            base_url,
            model: s.model.clone(),
            temperature: s.temperature,
            max_tokens: s.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            effort: s.effort.clone().filter(|e| !e.trim().is_empty()),
            server_tools: s
                .server_tools
                .iter()
                .map(|t| server_tool(t))
                .collect::<anyhow::Result<_>>()?,
            headers,
            turns: Mutex::new(HashMap::new()),
            replay: AtomicBool::new(true),
        })
    }

    /// The request body.  With `replay`, assistant turns this client saw go
    /// back with their thinking blocks.  Returns whether any did.
    fn body(&self, req: &ChatRequest, replay: bool) -> (Value, bool) {
        let system: Vec<&str> = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.content.as_str())
            .collect();
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let mut replayed = false;
        let stored = |i: usize, m: &ChatMessage| -> Option<Vec<Value>> {
            let t = turns.get(&i).filter(|_| replay)?;
            let same = t.text == m.content
                && t.ids.len() == m.tool_calls.len()
                && t.ids.iter().zip(&m.tool_calls).all(|(a, b)| *a == b.id);
            same.then(|| t.content.clone())
        };
        let msgs = messages(&req.messages, &mut |i, m| {
            let c = stored(i, m);
            replayed |= c.is_some();
            c
        });
        drop(turns);
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "stream": true,
            "messages": msgs,
        });
        // Breakpoints on the last tool, the system prompt and the newest
        // message cache the fixed prefix and the conversation so far (rule
        // 11).  The tools come first and get their own, since the system
        // prompt names the session's cwd and date: without it a run of
        // sessions in fresh dirs writes every tool to the cache again each
        // time, tens of thousands of tokens on a big tool list.
        if !system.is_empty() {
            body["system"] = json!([{"type": "text", "text": system.join("\n\n"), "cache_control": {"type": "ephemeral"}}]);
        }
        if let Some(block) = body["messages"]
            .as_array_mut()
            .and_then(|m| m.last_mut())
            .and_then(|m| m["content"].as_array_mut())
            .and_then(|c| c.last_mut())
            // A thinking block can't carry a breakpoint.
            .filter(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        {
            block["cache_control"] = json!({"type": "ephemeral"});
        }
        if !req.tools.is_empty() || !self.server_tools.is_empty() {
            // Server tools first, so the breakpoint lands on the last of ours.
            let mut tools = self.server_tools.clone();
            tools.extend(req.tools.iter().map(
                |t| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema}),
            ));
            if !req.tools.is_empty()
                && let Some(last) = tools.last_mut()
            {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
            body["tools"] = Value::Array(tools);
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(e) = &self.effort {
            body["output_config"] = json!({"effort": e});
        }
        (body, replayed)
    }

    /// Keeps a response's blocks when it thought, so the next request can
    /// send them back.  `index` is where the turn lands in the conversation.
    fn remember(&self, index: usize, s: &Stream) {
        if !s.thought() {
            return;
        }
        let turn = Turn {
            text: s.text.clone(),
            ids: s.tool_calls().into_iter().map(|c| c.id).collect(),
            content: s.content(),
        };
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(index, turn);
    }

    async fn stream(
        &self,
        body: &Value,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<(Stream, u64)> {
        let started = Instant::now();
        let resp = http::post(&self.client, &self.url, &self.headers, body, &self.base_url).await?;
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
        Ok((s, ttft.unwrap_or(0)))
    }
}

/// A server tool's declaration, from its name.
fn server_tool(name: &str) -> anyhow::Result<Value> {
    Ok(match name {
        "web_search" => {
            json!({"type": "web_search_20260318", "name": "web_search", "max_uses": 10})
        }
        "web_fetch" => json!({"type": "web_fetch_20260318", "name": "web_fetch", "max_uses": 20}),
        other => bail!("unknown server tool {other:?}: use web_search or web_fetch"),
    })
}

/// Whether a refusal is about replayed thinking: a signature bound to another
/// conversation, model or account.  The answer then is the same request
/// without the blocks, which the API always accepts.
fn refused_thinking(e: &anyhow::Error) -> bool {
    e.downcast_ref::<http::Status>().is_some_and(|s| {
        s.code == 400 && (s.body.contains("thinking") || s.body.contains("signature"))
    })
}

/// Maps the conversation to content blocks.  The API wants user and assistant
/// turns to alternate, and tool results ride in a user turn, so consecutive
/// messages that land on the same side are merged.  `stored` returns an
/// assistant turn's blocks as the API sent them, when the client has them.
fn messages(
    msgs: &[ChatMessage],
    stored: &mut dyn FnMut(usize, &ChatMessage) -> Option<Vec<Value>>,
) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for (i, m) in msgs.iter().enumerate() {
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
            Role::Assistant => match stored(i, m) {
                Some(content) => ("assistant", content),
                None => {
                    let mut b: Vec<Value> = text_block(&m.content).into_iter().collect();
                    b.extend(m.tool_calls.iter().map(|c| {
                        json!({"type": "tool_use", "id": c.id, "name": c.name, "input": tool_input(&c.arguments)})
                    }));
                    ("assistant", b)
                }
            },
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

/// The API wants an object, and a model can emit broken JSON.  The tool
/// already got the raw text and said what was wrong with it.
fn tool_input(arguments: &str) -> Value {
    serde_json::from_str::<Value>(arguments)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn text_block(text: &str) -> Option<Value> {
    (!text.is_empty()).then(|| json!({"type": "text", "text": text}))
}

enum Block {
    Text(String, Vec<Value>),
    /// Thinking text is often empty (the API omits it by default) while the
    /// signature still carries the reasoning, so the block is kept regardless.
    Thinking {
        thinking: String,
        signature: String,
    },
    Redacted(String),
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
    /// A server tool's call or result, kept whole to go back verbatim.  A
    /// call's input streams in as JSON like a tool's.
    Server {
        block: Value,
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
                    Some("text") => Block::Text(s("text"), Vec::new()),
                    Some("thinking") => Block::Thinking {
                        thinking: s("thinking"),
                        signature: s("signature"),
                    },
                    Some("redacted_thinking") => Block::Redacted(s("data")),
                    Some("tool_use") => Block::ToolUse {
                        id: s("id"),
                        name: s("name"),
                        json: String::new(),
                    },
                    Some(t) if t == "server_tool_use" || t.ends_with("_tool_result") => {
                        Block::Server {
                            block: cb.clone(),
                            json: String::new(),
                        }
                    }
                    _ => Block::Other,
                };
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let d = &v["delta"];
                let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("");
                match (s("type"), self.blocks.get_mut(&index)) {
                    ("text_delta", block) if !s("text").is_empty() => {
                        on_delta(s("text"));
                        self.text.push_str(s("text"));
                        if let Some(Block::Text(t, _)) = block {
                            t.push_str(s("text"));
                        }
                        return Ok(true);
                    }
                    ("input_json_delta", Some(Block::ToolUse { json, .. })) => {
                        json.push_str(s("partial_json"));
                        return Ok(true);
                    }
                    ("input_json_delta", Some(Block::Server { json, .. })) => {
                        json.push_str(s("partial_json"));
                        return Ok(true);
                    }
                    ("citations_delta", Some(Block::Text(_, cites))) => {
                        if let Some(c) = d.get("citation") {
                            cites.push(c.clone());
                        }
                    }
                    ("thinking_delta", block) => {
                        self.reasoning_chars += s("thinking").len();
                        if let Some(Block::Thinking { thinking, .. }) = block {
                            thinking.push_str(s("thinking"));
                        }
                        return Ok(true);
                    }
                    ("signature_delta", Some(Block::Thinking { signature, .. })) => {
                        signature.push_str(s("signature"));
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

    fn thought(&self) -> bool {
        self.blocks.values().any(|b| {
            matches!(
                b,
                Block::Thinking { .. } | Block::Redacted(_) | Block::Server { .. }
            ) || matches!(b, Block::Text(_, c) if !c.is_empty())
        })
    }

    /// Appends `next`, the rest of a turn the API paused: its blocks after
    /// this one's, its usage added on.
    fn absorb(&mut self, next: Stream) {
        let base = self.blocks.keys().next_back().map_or(0, |k| k + 1);
        for (k, b) in next.blocks {
            self.blocks.insert(base + k, b);
        }
        self.text.push_str(&next.text);
        self.reasoning_chars += next.reasoning_chars;
        self.usage.prompt += next.usage.prompt;
        self.usage.cached += next.usage.cached;
        self.usage.completion += next.usage.completion;
        self.finish = next.finish;
        self.done = next.done;
    }

    /// The response's content blocks in order, as the next request should
    /// send them back.  Empty text blocks are dropped (the API refuses them),
    /// and empty thinking blocks are not (their signature is the reasoning).
    fn content(&self) -> Vec<Value> {
        self.blocks
            .values()
            .filter_map(|b| match b {
                Block::Text(t, cites) if !cites.is_empty() && !t.is_empty() => {
                    Some(json!({"type": "text", "text": t, "citations": cites}))
                }
                Block::Text(t, _) => text_block(t),
                Block::Thinking {
                    thinking,
                    signature,
                } => {
                    Some(json!({"type": "thinking", "thinking": thinking, "signature": signature}))
                }
                Block::Redacted(data) => Some(json!({"type": "redacted_thinking", "data": data})),
                Block::ToolUse { id, name, json } => Some(
                    json!({"type": "tool_use", "id": id, "name": name, "input": tool_input(json)}),
                ),
                Block::Server { block, json } => {
                    let mut b = block.clone();
                    if !json.is_empty() {
                        b["input"] = tool_input(json);
                    }
                    Some(b)
                }
                Block::Other => None,
            })
            .collect()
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
                _ => None,
            })
            .collect()
    }

    /// The response for the loop.  Its `reasoning` is for the trace: this
    /// client sends thinking back from the blocks it keeps, signatures and
    /// all, whatever the loop does with the text.
    pub fn into_response(self, ttft_ms: u64) -> ChatResponse {
        let reasoning = self
            .blocks
            .values()
            .filter_map(|b| match b {
                Block::Thinking { thinking, .. } if !thinking.is_empty() => Some(thinking.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        ChatResponse {
            tool_calls: self.tool_calls(),
            text: self.text,
            usage: self.usage,
            finish: self.finish,
            ttft_ms,
            reasoning,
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
        let (body, replayed) = self.body(req, self.replay.load(Ordering::Relaxed));
        let (mut body, mut s, ttft) = match self.stream(&body, on_delta).await {
            Err(e) if replayed && refused_thinking(&e) => {
                self.replay.store(false, Ordering::Relaxed);
                let body = self.body(req, false).0;
                let (s, t) = self.stream(&body, on_delta).await?;
                (body, s, t)
            }
            r => {
                let (s, t) = r?;
                (body, s, t)
            }
        };
        // A long server-tool turn comes back paused; sending it back as it
        // stands lets the model carry on where it stopped.
        let mut resumes = 0;
        while s.finish == "pause_turn" && resumes < MAX_RESUMES {
            resumes += 1;
            if let Some(m) = body["messages"].as_array_mut() {
                if m.last().is_some_and(|l| l["role"] == "assistant") {
                    m.pop();
                }
                m.push(json!({"role": "assistant", "content": s.content()}));
            }
            let (next, _) = self.stream(&body, on_delta).await?;
            s.absorb(next);
        }
        self.remember(req.messages.len(), &s);
        Ok(s.into_response(ttft))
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
        assert_eq!(s.into_response(0).reasoning, "hmm");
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
                keywords: String::new(),
            }],
        };
        let (b, replayed) = m.body(&req, true);
        assert!(!replayed);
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
        assert_eq!(b["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["max_tokens"], DEFAULT_MAX_TOKENS);
        assert!(b.get("output_config").is_none());
    }

    fn feed_all(s: &mut Stream, events: &[&str]) {
        let mut on = |_: &str| {};
        for e in events {
            s.feed(e, &mut on).unwrap();
        }
    }

    /// Thinking, a progress note, more thinking, then a tool call: what a
    /// Claude 5.5 model sends with its thinking text omitted.
    const THOUGHT_THEN_TOOL: &[&str] = &[
        r#"{"type":"message_start","message":{"usage":{"input_tokens":10}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"one"}}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Looking."}}"#,
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#,
        r#"{"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"tu9","name":"read","input":{}}}"#,
        r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
        r#"{"type":"message_stop"}"#,
    ];

    #[test]
    fn content_keeps_empty_thinking_with_its_signature_in_order() {
        let mut s = Stream::default();
        feed_all(&mut s, THOUGHT_THEN_TOOL);
        assert!(s.thought());
        assert_eq!(
            s.content(),
            vec![
                json!({"type": "thinking", "thinking": "", "signature": "sig-one"}),
                json!({"type": "text", "text": "Looking."}),
                json!({"type": "redacted_thinking", "data": "opaque"}),
                json!({"type": "tool_use", "id": "tu9", "name": "read", "input": {"path": "a"}}),
            ]
        );
    }

    fn haiku() -> AnthropicModel {
        AnthropicModel::new(
            &ModelSettings {
                kind: "anthropic".into(),
                base_url: "https://gw.example".into(),
                effort: Some("low".into()),
                ..Default::default()
            },
            false,
        )
        .unwrap()
    }

    fn after_tool(text: &str, id: &str) -> ChatRequest {
        ChatRequest {
            messages: vec![
                ChatMessage::new(Role::System, "sys"),
                ChatMessage::new(Role::User, "go"),
                ChatMessage {
                    tool_calls: vec![ToolCall {
                        id: id.into(),
                        name: "read".into(),
                        arguments: r#"{"path":"a"}"#.into(),
                    }],
                    ..ChatMessage::new(Role::Assistant, text)
                },
                ChatMessage {
                    tool_call_id: Some(id.into()),
                    ..ChatMessage::new(Role::Tool, "a body")
                },
            ],
            tools: vec![],
        }
    }

    #[test]
    fn a_turn_that_thought_goes_back_verbatim_and_only_where_it_was() {
        let m = haiku();
        let mut s = Stream::default();
        feed_all(&mut s, THOUGHT_THEN_TOOL);
        m.remember(2, &s);

        let (b, replayed) = m.body(&after_tool("Looking.", "tu9"), true);
        assert!(replayed);
        assert_eq!(b["output_config"]["effort"], "low");
        let turn = &b["messages"][1];
        assert_eq!(turn["role"], "assistant");
        assert_eq!(turn["content"].as_array().unwrap().len(), 4);
        assert_eq!(turn["content"][0]["signature"], "sig-one");
        assert_eq!(
            b["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );

        let (b, replayed) = m.body(&after_tool("Looking.", "tu9"), false);
        assert!(!replayed);
        assert_eq!(b["messages"][1]["content"][0]["type"], "text");

        // A different turn at the same place is someone else's history.
        let (b, replayed) = m.body(&after_tool("Looking.", "other"), true);
        assert!(!replayed);
        assert_eq!(b["messages"][1]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_turn_without_thinking_is_not_kept() {
        let m = haiku();
        let mut s = Stream::default();
        feed_all(
            &mut s,
            &[
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        );
        m.remember(2, &s);
        assert!(m.turns.lock().unwrap().is_empty());
    }

    #[test]
    fn a_turn_that_searched_is_kept_with_its_results_and_citations() {
        let mut s = Stream::default();
        feed_all(
            &mut s,
            &[
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"s1","name":"web_fetch","input":{}}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"url\":\"https://x.example\"}"}}"#,
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"web_fetch_tool_result","tool_use_id":"s1","content":{"type":"web_fetch_result","url":"https://x.example"}}}"#,
                r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
                r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"It says so."}}"#,
                r#"{"type":"content_block_delta","index":2,"delta":{"type":"citations_delta","citation":{"type":"char_location","cited_text":"so"}}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        );
        assert!(s.thought());
        let c = s.content();
        assert_eq!(c[0]["input"]["url"], "https://x.example");
        assert_eq!(c[1]["type"], "web_fetch_tool_result");
        assert_eq!(c[2]["citations"][0]["cited_text"], "so");
        assert!(server_tool("bash").is_err());
    }

    #[test]
    fn only_a_400_about_thinking_drops_the_replay() {
        let status = |code, body: &str| {
            anyhow::Error::new(http::Status {
                code,
                body: body.into(),
                message: String::new(),
            })
        };
        assert!(refused_thinking(&status(
            400,
            "messages.1.content.0: Invalid `signature` in `thinking` block"
        )));
        assert!(!refused_thinking(&status(400, "max_tokens is too large")));
        assert!(!refused_thinking(&status(500, "thinking went wrong")));
        assert!(!refused_thinking(&anyhow::anyhow!("thinking")));
    }
}
