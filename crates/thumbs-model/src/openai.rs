//! OpenAI-compatible `/chat/completions`, streaming.  This is how the local
//! reference model is reached (llama-server, vLLM, Ollama and most gateways
//! speak it).

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::bail;
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderMap};
use serde_json::{Value, json};
use thumbs_core::{ChatMessage, ChatRequest, ChatResponse, Model, Role, ToolCall, Usage};

use crate::{ModelSettings, api_key, http};

/// End-of-turn tokens that leak into content when a llama.cpp server runs with
/// `--special`, which Gemma 4 needs so its string tool arguments survive
/// detokenizing.  They arrive as one whole delta, so dropping exact matches is enough.
const END_OF_TURN_MARKERS: &[&str] = &["<turn|>", "<end_of_turn>", "<|im_end|>", "<|eot_id|>"];

pub struct OpenAiModel {
    client: Client,
    base_url: String,
    url: String,
    model: String,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
    headers: HeaderMap,
    /// What a server attached to each tool call it made, by call id, to go
    /// back with the call.  Gemini puts its thought signature there and
    /// refuses a replayed call without it.
    extras: Mutex<HashMap<String, Value>>,
    /// The same for every call of a response, from the one that carried it.
    /// Gemini signs only the first of parallel calls, and the loop can keep
    /// a call out of the history (a goal), so the first call that goes back
    /// takes the signature.
    shared: Mutex<HashMap<String, Value>>,
}

impl OpenAiModel {
    pub fn new(s: &ModelSettings) -> anyhow::Result<Self> {
        let base_url = s.base_url.trim_end_matches('/').to_string();
        let mut headers = http::headers(&s.headers)?;
        if let Some(key) = api_key(s)? {
            headers.insert(AUTHORIZATION, http::secret(&format!("Bearer {key}"))?);
        }
        Ok(OpenAiModel {
            client: http::client(s.proxy.as_deref())?,
            url: format!("{base_url}/chat/completions"),
            base_url,
            model: s.model.clone(),
            temperature: s.temperature,
            max_tokens: s.max_tokens,
            headers,
            extras: Mutex::new(HashMap::new()),
            shared: Mutex::new(HashMap::new()),
        })
    }

    fn body(&self, req: &ChatRequest) -> Value {
        let extras = self.extras.lock().unwrap_or_else(|e| e.into_inner());
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut body = json!({
            "model": self.model,
            "messages": req.messages.iter().map(|m| message(m, &extras, &shared)).collect::<Vec<_>>(),
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if !req.tools.is_empty() {
            body["tools"] = req
                .tools
                .iter()
                .map(|t| {
                    json!({"type": "function", "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }})
                })
                .collect();
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(n) = self.max_tokens {
            body["max_tokens"] = json!(n);
        }
        body
    }
}

fn message(
    m: &ChatMessage,
    extras: &HashMap<String, Value>,
    shared: &HashMap<String, Value>,
) -> Value {
    let mut v = role_message(m);
    if let Some(calls) = v.get_mut("tool_calls").and_then(Value::as_array_mut) {
        let own = m.tool_calls.iter().any(|c| extras.contains_key(&c.id));
        for (i, (call, c)) in calls.iter_mut().zip(&m.tool_calls).enumerate() {
            let extra = match own {
                true => extras.get(&c.id),
                false if i == 0 => shared.get(&c.id),
                false => None,
            };
            if let Some(extra) = extra {
                call["extra_content"] = extra.clone();
            }
        }
    }
    // llama.cpp reads an assistant turn's thinking back from the field it
    // streams it in, and a chat template decides what to render; Pi sends it
    // the same way.
    if m.role == Role::Assistant && !m.reasoning.is_empty() {
        v["reasoning_content"] = json!(m.reasoning);
    }
    v
}

fn role_message(m: &ChatMessage) -> Value {
    match m.role {
        Role::System => json!({"role": "system", "content": m.content}),
        Role::User => json!({"role": "user", "content": m.content}),
        Role::Tool => json!({
            "role": "tool",
            "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
            "content": m.content,
        }),
        Role::Assistant if m.tool_calls.is_empty() => {
            json!({"role": "assistant", "content": m.content})
        }
        Role::Assistant => {
            let calls: Vec<Value> = m
                .tool_calls
                .iter()
                .map(|c| {
                    let args = replay_arguments(&c.arguments);
                    json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": args}})
                })
                .collect();
            let content = if m.content.is_empty() {
                Value::Null
            } else {
                json!(m.content)
            };
            json!({"role": "assistant", "content": content, "tool_calls": calls})
        }
    }
}

/// A call's arguments as they go back to the server.  Servers reject anything
/// but a JSON object, which would fail every later turn of the session.  `{}`
/// is what an empty string meant, and stands in for a malformed one, whose
/// tool result already says what was wrong.
pub(crate) fn replay_arguments(args: &str) -> &str {
    match serde_json::from_str::<serde_json::Map<String, Value>>(args) {
        Ok(_) => args,
        Err(_) => "{}",
    }
}

/// Folds streamed chunks into one response.
#[derive(Default)]
pub(crate) struct Stream {
    pub text: String,
    /// Reasoning stays out of the streamed text; the loop decides whether it
    /// goes back.
    pub reasoning: String,
    /// The calls, in the order they started.
    calls: BTreeMap<u64, ToolCall>,
    /// Which call each index on the wire last meant.
    slots: BTreeMap<u64, u64>,
    /// Each call's `extra_content`, by its key in `calls`.
    extras: BTreeMap<u64, Value>,
    pub usage: Usage,
    pub finish: String,
    pub done: bool,
}

impl Stream {
    /// Applies one SSE `data:` payload.  Returns whether it carried a token of
    /// any kind, for time to first token.
    pub fn feed(
        &mut self,
        data: &str,
        on_delta: &mut (dyn FnMut(&str) + Send + '_),
    ) -> anyhow::Result<bool> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(false);
        }
        let v: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(e) => bail!("the server streamed something that isn't JSON ({e}): {data}"),
        };
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| err.to_string(), str::to_string);
            bail!("the model server reported an error mid-stream: {msg}");
        }
        self.usage_from(&v);
        let mut token = false;
        let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
            return Ok(false);
        };
        if let Some(f) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish = f.to_string();
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(false);
        };
        if let Some(t) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty() && !END_OF_TURN_MARKERS.contains(t))
        {
            on_delta(t);
            self.text.push_str(t);
            token = true;
        }
        // Some servers send the same thinking under both names in one delta,
        // and doubled thinking would go back to the model.
        if let Some(r) = ["reasoning_content", "reasoning"].iter().find_map(|key| {
            delta
                .get(*key)
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
        }) {
            self.reasoning.push_str(r);
            token = true;
        }
        for (i, tc) in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let wire = tc.get("index").and_then(Value::as_u64).unwrap_or(i as u64);
            let text = |v: Option<&Value>| {
                v.and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let id = text(tc.get("id"));
            let named = text(tc.pointer("/function/name")).is_some();
            // Gemini can stream parallel calls that all land on one index,
            // so a new id with a name starts a new call.  A new id alone
            // doesn't: some servers make one up for every fragment.
            let index = match self.slots.get(&wire) {
                Some(slot)
                    if !(named
                        && id.is_some()
                        && self
                            .calls
                            .get(slot)
                            .is_some_and(|c| !c.id.is_empty() && Some(&c.id) != id.as_ref())) =>
                {
                    *slot
                }
                _ => self.calls.len() as u64,
            };
            self.slots.insert(wire, index);
            let call = self.calls.entry(index).or_insert_with(|| ToolCall {
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
            if let Some(extra) = tc.get("extra_content").filter(|e| !e.is_null()) {
                self.extras.insert(index, extra.clone());
            }
            if let Some(id) = id {
                call.id = id;
            }
            let f = tc.get("function");
            // The name arrives whole in the first fragment.  Some servers
            // repeat it later, so only the first one counts.
            if let Some(name) = f.and_then(|f| f.get("name")).and_then(Value::as_str)
                && call.name.is_empty()
            {
                call.name = name.to_string();
            }
            if let Some(args) = f.and_then(|f| f.get("arguments")).and_then(Value::as_str) {
                call.arguments.push_str(args);
            }
            token = true;
        }
        Ok(token)
    }

    fn usage_from(&mut self, v: &Value) {
        let Some(u) = v.get("usage").filter(|u| u.is_object()) else {
            return;
        };
        let n = |x: Option<&Value>| x.and_then(Value::as_u64);
        if let Some(p) = n(u.get("prompt_tokens")) {
            self.usage.prompt = p;
        }
        if let Some(c) = n(u.get("completion_tokens")) {
            self.usage.completion = c;
        }
        let cached = n(u.pointer("/prompt_tokens_details/cached_tokens"))
            .or_else(|| n(v.pointer("/timings/cache_n")));
        if let Some(c) = cached {
            self.usage.cached = c;
        }
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.calls
            .iter()
            .filter(|(_, c)| !c.name.is_empty())
            .map(|(i, c)| ToolCall {
                id: call_id(*i, c),
                name: c.name.clone(),
                arguments: c.arguments.clone(),
            })
            .collect()
    }

    /// Each call's `extra_content`, by the id it goes back under.
    fn extras(&self) -> Vec<(String, Value)> {
        self.extras
            .iter()
            .filter_map(|(i, e)| Some((call_id(*i, self.calls.get(i)?), e.clone())))
            .collect()
    }

    pub fn into_response(self, ttft_ms: u64) -> ChatResponse {
        ChatResponse {
            tool_calls: self.tool_calls(),
            text: END_OF_TURN_MARKERS
                .iter()
                .fold(self.text, |t, m| t.trim_end_matches(m).to_string()),
            usage: self.usage,
            finish: self.finish,
            ttft_ms,
            reasoning: self.reasoning,
        }
    }
}

fn call_id(index: u64, c: &ToolCall) -> String {
    if c.id.is_empty() {
        format!("call_{index}")
    } else {
        c.id.clone()
    }
}

#[async_trait]
impl Model for OpenAiModel {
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
                "the stream from {} ended before the model finished: the server may have crashed or dropped the connection",
                self.url
            );
        }
        let extras = s.extras();
        if let Some((_, first)) = extras.first() {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            for c in s.tool_calls() {
                shared.insert(c.id, first.clone());
            }
        }
        self.extras
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(extras);
        Ok(s.into_response(ttft.unwrap_or(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thumbs_proto::ToolSpec;

    #[test]
    fn a_tool_calls_extra_content_goes_back_with_it() {
        let (s, _) = run(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","extra_content":{"google":{"thought_signature":"sig"}},"function":{"name":"ls","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        let m = OpenAiModel::new(&ModelSettings::default()).unwrap();
        m.extras.lock().unwrap().extend(s.extras());
        let mut asked = ChatMessage::new(Role::Assistant, "");
        asked.tool_calls = s.tool_calls();
        let body = m.body(&ChatRequest {
            messages: vec![ChatMessage::new(Role::User, "hi"), asked],
            tools: vec![],
        });
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "sig"
        );
        assert!(body["messages"][0].get("extra_content").is_none());

        // Two calls signed once, and the signed one kept out of the history.
        let (s, _) = run(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"g","extra_content":{"google":{"thought_signature":"two"}},"function":{"name":"goal","arguments":"{}"}},{"index":1,"id":"l","function":{"name":"ls","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        let extras = s.extras();
        let mut shared = m.shared.lock().unwrap();
        for c in s.tool_calls() {
            shared.insert(c.id, extras[0].1.clone());
        }
        drop(shared);
        m.extras.lock().unwrap().extend(extras);
        let mut asked = ChatMessage::new(Role::Assistant, "");
        asked.tool_calls = s
            .tool_calls()
            .into_iter()
            .filter(|c| c.name == "ls")
            .collect();
        let body = m.body(&ChatRequest {
            messages: vec![asked],
            tools: vec![],
        });
        assert_eq!(
            body["messages"][0]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "two"
        );
    }

    fn run(chunks: &[&str]) -> (Stream, String) {
        let mut s = Stream::default();
        let mut seen = String::new();
        let mut on = |t: &str| seen.push_str(t);
        for c in chunks {
            s.feed(c, &mut on).unwrap();
        }
        (s, seen)
    }

    #[test]
    fn content_streams_to_delta_and_text() {
        let (s, seen) = run(&[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"lo"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ]);
        assert_eq!(s.text, "Hello");
        assert_eq!(seen, "Hello");
        assert_eq!(s.finish, "stop");
        assert!(s.done);
    }

    #[test]
    fn tool_call_fragments_accumulate_by_index() {
        let (s, _) = run(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"pa"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"bash","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        let calls = s.tool_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a.rs"}"#.into()
            }
        );
        assert_eq!(calls[1].name, "bash");
        assert_eq!(s.finish, "tool_calls");
        assert!(s.text.is_empty());
    }

    #[test]
    fn parallel_calls_on_one_index_stay_apart() {
        for index in [r#""index":0,"#, ""] {
            let chunk = |rest: &str| {
                format!(r#"{{"choices":[{{"delta":{{"tool_calls":[{{{index}{rest}}}]}}}}]}}"#)
            };
            let chunks = [
                chunk(
                    r#""id":"a","extra_content":{"sig":1},"function":{"name":"ls","arguments":"{}"}"#,
                ),
                chunk(r#""id":"b","function":{"name":"bash","arguments":"{\"command\":"}"#),
                chunk(r#""function":{"arguments":"\"pwd\"}"}"#),
            ];
            let (s, _) = run(&chunks.each_ref().map(String::as_str));
            let calls = s.tool_calls();
            let got: Vec<_> = calls
                .iter()
                .map(|c| (c.id.as_str(), c.name.as_str(), c.arguments.as_str()))
                .collect();
            assert_eq!(
                got,
                [("a", "ls", "{}"), ("b", "bash", r#"{"command":"pwd"}"#)]
            );
            assert_eq!(s.extras(), [("a".to_string(), json!({"sig": 1}))]);
        }
    }

    #[test]
    fn a_new_id_without_a_name_continues_the_call() {
        let (s, _) = run(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"ls","arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"b","function":{"arguments":"}"}}]}}]}"#,
        ]);
        assert_eq!(s.tool_calls().len(), 1);
        assert_eq!(s.tool_calls()[0].arguments, "{}");
    }

    #[test]
    fn malformed_arguments_go_back_as_an_empty_object() {
        for bad in ["", "{}{\"a\":1}", "{\"a\":", "[1]"] {
            assert_eq!(replay_arguments(bad), "{}", "{bad}");
        }
        assert_eq!(replay_arguments(r#"{"a":1}"#), r#"{"a":1}"#);
    }

    #[test]
    fn usage_with_cached_tokens_and_llama_fallback() {
        let (s, _) = run(&[
            r#"{"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":100}}}"#,
        ]);
        assert_eq!(
            s.usage,
            Usage {
                prompt: 120,
                completion: 7,
                cached: 100
            }
        );
        let (s, _) = run(&[
            r#"{"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":3},"timings":{"cache_n":42}}"#,
        ]);
        assert_eq!(s.usage.cached, 42);
    }

    #[test]
    fn reasoning_is_kept_apart_from_text() {
        let (s, seen) = run(&[
            r#"{"choices":[{"delta":{"reasoning_content":"let me "}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"think"}}]}"#,
            r#"{"choices":[{"delta":{"content":"4"}}]}"#,
        ]);
        assert_eq!(s.text, "4");
        assert_eq!(seen, "4");
        let r = s.into_response(0);
        assert_eq!(
            (r.text.as_str(), r.reasoning.as_str()),
            ("4", "let me think")
        );
    }

    #[test]
    fn reasoning_under_both_names_counts_once() {
        let (s, _) = run(&[
            r#"{"choices":[{"delta":{"reasoning_content":"hm","reasoning":"hm"}}]}"#,
            r#"{"choices":[{"delta":{"reasoning":" ok"}}]}"#,
        ]);
        assert_eq!(s.reasoning, "hm ok");
    }

    #[test]
    fn assistant_reasoning_goes_back_as_reasoning_content() {
        let m = OpenAiModel::new(&ModelSettings::default()).unwrap();
        let call = ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        let req = ChatRequest {
            messages: vec![
                ChatMessage {
                    reasoning: "look first".into(),
                    tool_calls: vec![call],
                    ..ChatMessage::new(Role::Assistant, "")
                },
                ChatMessage {
                    reasoning: "done".into(),
                    ..ChatMessage::new(Role::Assistant, "ok")
                },
                ChatMessage::new(Role::Assistant, "plain"),
                ChatMessage {
                    reasoning: "never sent".into(),
                    ..ChatMessage::new(Role::User, "hi")
                },
            ],
            tools: vec![],
        };
        let b = m.body(&req);
        assert_eq!(b["messages"][0]["reasoning_content"], "look first");
        assert_eq!(b["messages"][0]["tool_calls"][0]["id"], "c1");
        assert_eq!(b["messages"][1]["reasoning_content"], "done");
        assert_eq!(b["messages"][1]["content"], "ok");
        assert!(b["messages"][2].get("reasoning_content").is_none());
        assert!(b["messages"][3].get("reasoning_content").is_none());
    }

    #[test]
    fn stream_errors_and_garbage_are_reported() {
        let mut s = Stream::default();
        let mut on = |_: &str| {};
        let e = s
            .feed(r#"{"error":{"message":"context too long"}}"#, &mut on)
            .unwrap_err();
        assert!(e.to_string().contains("context too long"));
        assert!(s.feed("not json", &mut on).is_err());
    }

    #[test]
    fn request_maps_roles_tools_and_settings() {
        let m = OpenAiModel::new(&ModelSettings {
            temperature: Some(0.5),
            max_tokens: Some(64),
            model: "m".into(),
            ..ModelSettings::default()
        })
        .unwrap();
        let call = ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: String::new(),
        };
        let req = ChatRequest {
            messages: vec![
                ChatMessage::new(Role::System, "sys"),
                ChatMessage::new(Role::User, "hi"),
                ChatMessage {
                    tool_calls: vec![call],
                    ..ChatMessage::new(Role::Assistant, "")
                },
                ChatMessage {
                    tool_call_id: Some("c1".into()),
                    ..ChatMessage::new(Role::Tool, "file")
                },
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read a file".into(),
                input_schema: json!({"type": "object"}),
                version: 1,
                source: "builtin".into(),
                domains: vec![],
                chest: None,
                keywords: String::new(),
            }],
        };
        let b = m.body(&req);
        assert_eq!(b["stream_options"]["include_usage"], true);
        assert_eq!(b["temperature"], 0.5);
        assert_eq!(b["max_tokens"], 64);
        assert_eq!(b["messages"][2]["content"], Value::Null);
        assert_eq!(
            b["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{}"
        );
        assert_eq!(
            b["messages"][3],
            json!({"role": "tool", "tool_call_id": "c1", "content": "file"})
        );
        assert_eq!(
            b["tools"][0]["function"]["parameters"],
            json!({"type": "object"})
        );
        assert_eq!(m.url, "http://127.0.0.1:8080/v1/chat/completions");
    }
}
