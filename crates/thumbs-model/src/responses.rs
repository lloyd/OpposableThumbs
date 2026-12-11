//! OpenAI's Responses API, streaming: how an OpenAI key or a ChatGPT plan
//! answers.  Nothing is stored on their side, so each request carries the
//! whole conversation.

use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderMap};
use serde_json::{Value, json};
use thumbs_core::{ChatMessage, ChatRequest, ChatResponse, Model, Role, ToolCall, Usage};
use thumbs_proto::Hidden;

use crate::http;

/// A key or access token whoever holds it can replace, as a sign-in's expire.
pub type Token = Arc<RwLock<Hidden>>;

/// A plan only takes function tools grouped under a name.
const NAMESPACE: &str = "thumbs";

pub struct Responses {
    client: Client,
    base_url: String,
    model: String,
    token: Token,
    plan: bool,
    /// Sent with every request, besides the token.
    headers: HeaderMap,
    /// Turns as the API sent them: reasoning goes back encrypted, and only
    /// whole turns carry it.
    turns: Mutex<Vec<Turn>>,
}

struct Turn {
    text: String,
    ids: Vec<String>,
    items: Vec<Value>,
}

impl Responses {
    /// `plan` is whether `token` spends a ChatGPT plan, whose requests take
    /// fewer fields than a key's.
    pub fn new(base_url: &str, model: &str, token: Token, plan: bool) -> anyhow::Result<Responses> {
        Ok(Responses {
            client: http::client(None)?,
            base_url: base_url.trim_end_matches('/').into(),
            model: model.into(),
            token,
            plan,
            headers: HeaderMap::new(),
            turns: Mutex::new(Vec::new()),
        })
    }

    /// A model `kind = "responses"` in a config describes: a key from the
    /// usual places, a proxy and headers.  With no key, no `Authorization`
    /// goes out, for a gateway that signs requests itself.
    pub fn from_settings(s: &crate::ModelSettings) -> anyhow::Result<Responses> {
        let key = crate::api_key(s)?.unwrap_or_default();
        Ok(Responses {
            client: http::client(s.proxy.as_deref())?,
            headers: http::headers(&s.headers)?,
            ..Responses::new(
                &s.base_url,
                &s.model,
                Arc::new(RwLock::new(Hidden(key))),
                false,
            )?
        })
    }

    fn body(&self, req: &ChatRequest) -> Value {
        let system: Vec<&str> = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.content.as_str())
            .collect();
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let mut input = Vec::new();
        for m in &req.messages {
            let kept = turns.iter().rev().find(|t| t.is(m));
            match kept {
                Some(t) => input.extend(t.items.iter().cloned()),
                None => self.say(m, &mut input),
            }
        }
        let mut body = json!({
            "model": self.model,
            "input": input,
            "store": false,
            "stream": true,
            "include": ["reasoning.encrypted_content"],
        });
        if !system.is_empty() {
            body["instructions"] = json!(system.join("\n\n"));
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                        "strict": false,
                    })
                })
                .collect();
            body["tools"] = if self.plan {
                json!([{
                    "type": "namespace",
                    "name": NAMESPACE,
                    "description": "Tools that run on the user's computer.",
                    "tools": tools,
                }])
            } else {
                json!(tools)
            };
        }
        body
    }

    /// A message as input items.
    fn say(&self, m: &ChatMessage, out: &mut Vec<Value>) {
        match m.role {
            Role::System => {}
            Role::User => out.push(json!({"role": "user", "content": m.content})),
            Role::Tool => out.push(json!({
                "type": "function_call_output",
                "call_id": m.tool_call_id.clone().unwrap_or_default(),
                "output": m.content,
            })),
            Role::Assistant => {
                if !m.content.is_empty() {
                    out.push(json!({"role": "assistant", "content": m.content}));
                }
                for c in &m.tool_calls {
                    let args = if c.arguments.trim().is_empty() {
                        "{}"
                    } else {
                        &c.arguments
                    };
                    let mut call = json!({
                        "type": "function_call",
                        "call_id": c.id,
                        "name": c.name,
                        "arguments": args,
                    });
                    if self.plan {
                        call["namespace"] = json!(NAMESPACE);
                    }
                    out.push(call);
                }
            }
        }
    }
}

impl Turn {
    fn is(&self, m: &ChatMessage) -> bool {
        m.role == Role::Assistant
            && self.text == m.content
            && self.ids.len() == m.tool_calls.len()
            && self.ids.iter().zip(&m.tool_calls).all(|(a, b)| *a == b.id)
    }
}

/// Folds streamed events into one response.
#[derive(Default)]
struct Stream {
    text: String,
    calls: Vec<ToolCall>,
    items: Vec<Value>,
    usage: Usage,
    finish: Option<String>,
}

impl Stream {
    /// Applies one event.  Returns whether it carried something the model
    /// made, for time to first token.
    fn feed(
        &mut self,
        data: &str,
        on_delta: &mut (dyn FnMut(&str) + Send + '_),
    ) -> anyhow::Result<bool> {
        if data.trim() == "[DONE]" {
            return Ok(false);
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| anyhow!("the server streamed something that isn't JSON ({e}): {data}"))?;
        let kind = v["type"].as_str().unwrap_or_default();
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                let t = v["delta"].as_str().unwrap_or_default();
                if !t.is_empty() {
                    on_delta(t);
                    self.text.push_str(t);
                }
            }
            "response.output_item.done" => {
                let mut item = v["item"].clone();
                if item["type"] == "function_call" {
                    let s = |k: &str| item[k].as_str().unwrap_or_default().to_string();
                    self.calls.push(ToolCall {
                        id: s("call_id"),
                        name: s("name"),
                        arguments: s("arguments"),
                    });
                }
                // An id names something stored, and nothing is.
                if let Some(o) = item.as_object_mut() {
                    o.remove("id");
                    o.remove("status");
                }
                self.items.push(item);
            }
            "response.completed" | "response.incomplete" => {
                let r = &v["response"];
                let n = |p: &str| r["usage"].pointer(p).and_then(Value::as_u64).unwrap_or(0);
                self.usage = Usage {
                    prompt: n("/input_tokens"),
                    completion: n("/output_tokens"),
                    cached: n("/input_tokens_details/cached_tokens"),
                };
                let cut = r["incomplete_details"]["reason"].as_str();
                self.finish = Some(match cut {
                    Some("max_output_tokens") => "length".into(),
                    Some(other) => other.into(),
                    None if !self.calls.is_empty() => "tool_calls".into(),
                    None => "stop".into(),
                });
            }
            "response.failed" => bail!("{}", said(&v["response"]["error"])),
            "error" => bail!(
                "{}",
                said(if v["error"].is_object() {
                    &v["error"]
                } else {
                    &v
                })
            ),
            _ => return Ok(false),
        }
        Ok(kind.ends_with(".delta") || kind == "response.output_item.done")
    }
}

/// What an error object says, with its code, which says what to do.
fn said(e: &Value) -> String {
    let code = e["code"].as_str().unwrap_or("no code");
    let message = e["message"].as_str().unwrap_or("the response failed");
    format!("{message} ({code})")
}

#[async_trait]
impl Model for Responses {
    fn name(&self) -> String {
        self.model.clone()
    }

    async fn complete(
        &self,
        req: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> anyhow::Result<ChatResponse> {
        let mut headers = self.headers.clone();
        let token = self.token.read().unwrap_or_else(|e| e.into_inner()).clone();
        if !token.0.is_empty() {
            headers.insert(AUTHORIZATION, http::secret(&format!("Bearer {}", token.0))?);
        }
        let url = format!("{}/responses", self.base_url);
        let started = Instant::now();
        let body = self.body(req);
        let resp = http::post(&self.client, &url, &headers, &body, &self.base_url).await?;
        let mut s = Stream::default();
        let mut ttft = None;
        http::read_sse(resp, &url, |ev| {
            if s.feed(&ev.data, on_delta)? && ttft.is_none() {
                ttft = Some(started.elapsed().as_millis() as u64);
            }
            Ok(s.finish.is_some())
        })
        .await?;
        let Some(finish) = s.finish else {
            bail!("the stream from {url} ended before the response did");
        };
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Turn {
                text: s.text.clone(),
                ids: s.calls.iter().map(|c| c.id.clone()).collect(),
                items: s.items,
            });
        Ok(ChatResponse {
            text: s.text,
            tool_calls: s.calls,
            usage: s.usage,
            finish,
            ttft_ms: ttft.unwrap_or_else(|| started.elapsed().as_millis() as u64),
            reasoning: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thumbs_proto::ToolSpec;

    fn model(plan: bool) -> Responses {
        let token = Arc::new(RwLock::new(Hidden("t".into())));
        Responses::new("http://x/v1/", "gpt", token, plan).unwrap()
    }

    fn request() -> ChatRequest {
        let mut call = ChatMessage::new(Role::Assistant, "");
        call.tool_calls.push(ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: String::new(),
        });
        let mut result = ChatMessage::new(Role::Tool, "text");
        result.tool_call_id = Some("call_1".into());
        let tool: ToolSpec = serde_json::from_value(json!({
            "name": "read", "description": "Reads.", "input_schema": {"type": "object"},
        }))
        .unwrap();
        ChatRequest {
            messages: vec![
                ChatMessage::new(Role::System, "be brief"),
                ChatMessage::new(Role::User, "hi"),
                call,
                result,
            ],
            tools: vec![tool],
        }
    }

    #[test]
    fn a_plan_request_groups_its_tools_and_sends_no_system_message() {
        let b = model(true).body(&request());
        assert_eq!(b["instructions"], "be brief");
        assert_eq!((&b["store"], &b["stream"]), (&json!(false), &json!(true)));
        assert_eq!(b["tools"][0]["type"], "namespace");
        assert_eq!(b["tools"][0]["tools"][0]["name"], "read");
        assert_eq!(b["input"][0], json!({"role": "user", "content": "hi"}));
        assert_eq!(b["input"][1]["namespace"], NAMESPACE);
        assert_eq!(b["input"][1]["arguments"], "{}");
        assert_eq!(b["input"][2]["type"], "function_call_output");
        for gone in ["temperature", "max_output_tokens", "previous_response_id"] {
            assert!(b.get(gone).is_none(), "{gone}");
        }
        let b = model(false).body(&request());
        assert_eq!(b["tools"][0]["name"], "read");
        assert!(b["input"][1].get("namespace").is_none());
    }

    #[test]
    fn a_stream_becomes_text_calls_and_usage() {
        let mut s = Stream::default();
        let mut seen = String::new();
        for e in [
            json!({"type": "response.created"}),
            json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "zz", "summary": []}}),
            json!({"type": "response.output_text.delta", "delta": "Hel"}),
            json!({"type": "response.output_text.delta", "delta": "lo"}),
            json!({"type": "response.output_item.done", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "namespace": "thumbs", "arguments": "{\"a\":1}"}}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 9, "output_tokens": 3, "input_tokens_details": {"cached_tokens": 4}}}}),
        ] {
            s.feed(&e.to_string(), &mut |t| seen.push_str(t)).unwrap();
        }
        assert_eq!((seen.as_str(), s.text.as_str()), ("Hello", "Hello"));
        assert_eq!(s.calls[0].name, "read");
        assert_eq!(s.finish.as_deref(), Some("tool_calls"));
        assert_eq!((s.usage.prompt, s.usage.cached), (9, 4));
        assert_eq!(s.items[0]["encrypted_content"], "zz");
        assert!(s.items.iter().all(|i| i.get("id").is_none()));
    }

    #[test]
    fn a_failure_says_its_code() {
        let mut s = Stream::default();
        let e = json!({"type": "response.failed", "response": {"error": {"code": "subscription_sharing_usage_limit_exceeded", "message": "Limit reached"}}});
        let e = s.feed(&e.to_string(), &mut |_| {}).unwrap_err().to_string();
        assert!(e.contains("usage_limit_exceeded"), "{e}");
    }
}
