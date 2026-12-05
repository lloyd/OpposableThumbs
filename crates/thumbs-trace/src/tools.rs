//! Tools that let an agent read its own traces: list, search, show, why and
//! stats.  Output is short plain text a small model can follow.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use thumbs_core::{Tool, ToolCx, ToolResult};
use thumbs_proto::ToolSpec;

use crate::analyze::{
    calls, render_at, render_calls, render_list, render_stats, render_tree, render_why, stats, why,
};
use crate::read::{load, load_all};
use crate::search::{TraceQuery, render_hits, search};

/// Most a tool returns, so one call can't flood a small model's context.
const MAX_OUT: usize = 6000;

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(TraceList),
        Arc::new(TraceSearch),
        Arc::new(TraceShow),
        Arc::new(TraceWhy),
        Arc::new(TraceStats),
    ]
}

fn spec(name: &str, description: &str, input_schema: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema,
        version: 1,
        source: "builtin".into(),
        domains: vec![],
        chest: None,
    }
}

fn reply(r: anyhow::Result<String>) -> ToolResult {
    match r {
        Ok(s) if s.trim().is_empty() => ToolResult::ok("nothing found"),
        Ok(s) => ToolResult::ok(cap(s)),
        Err(e) => ToolResult::err(e.to_string()),
    }
}

/// Keeps the head of long output and says how much was cut, so the model
/// knows to narrow its question.
fn cap(s: String) -> String {
    if s.len() <= MAX_OUT {
        return s;
    }
    let mut end = MAX_OUT;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let rest = s[end..].lines().count();
    format!("{}\n... {rest} more lines cut; narrow the query", &s[..end])
}

fn str_arg(input: &Value, k: &str) -> Option<String> {
    input
        .get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn u64_arg(input: &Value, k: &str) -> Option<u64> {
    input
        .get(k)
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
}

pub struct TraceList;

#[async_trait]
impl Tool for TraceList {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_list",
            "List recorded sessions, newest first: id, start time, turns, tool calls, wall time and the first user message.",
            json!({"type": "object", "properties": {"limit": {"type": "integer", "description": "most sessions to list, default 30"}}}),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let limit = u64_arg(&input, "limit").unwrap_or(30) as usize;
        let mut list = crate::list(&cx.host.trace_dir());
        list.truncate(limit);
        reply(Ok(render_list(&list)))
    }
}

pub struct TraceSearch;

#[async_trait]
impl Tool for TraceSearch {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_search",
            "Search session traces for text (case-insensitive substring). Each hit is `session #seq kind  snippet`; pass the seq to trace_show or trace_why.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "text to find; empty lists every event the filters allow"},
                    "kind": {"type": "string", "description": "only this event kind, e.g. tool.called, tool.returned, message, error"},
                    "tool": {"type": "string", "description": "only events about this tool"},
                    "session": {"type": "string", "description": "only this session; all sessions when absent"},
                    "in_payloads": {"type": "boolean", "description": "also search full tool inputs, outputs and model requests"},
                    "limit": {"type": "integer", "description": "most hits, default 40"}
                },
                "required": ["query"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let q = TraceQuery {
            text: str_arg(&input, "query").unwrap_or_default(),
            kinds: str_arg(&input, "kind").into_iter().collect(),
            tool: str_arg(&input, "tool"),
            session: str_arg(&input, "session"),
            in_payloads: input
                .get("in_payloads")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            limit: u64_arg(&input, "limit").unwrap_or(40) as usize,
            ..Default::default()
        };
        reply(search(&cx.host.trace_dir(), &q).map(|h| render_hits(&h)))
    }
}

pub struct TraceShow;

#[async_trait]
impl Tool for TraceShow {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_show",
            "Show a session's trace. With `at`, one event in full with its parent, children and neighbors. Without it, the whole session as a tree of `#seq what-happened` lines. `calls: true` lists only tool calls.",
            json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "session id; your own session when absent"},
                    "at": {"type": "integer", "description": "sequence number of the event to show"},
                    "around": {"type": "integer", "description": "neighbors on each side of `at`, default 3"},
                    "calls": {"type": "boolean", "description": "list tool calls one per line instead of the tree"}
                }
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let session = str_arg(&input, "session").unwrap_or_else(|| cx.session.clone());
        let r = load(&cx.host.trace_dir(), &session).and_then(|t| match u64_arg(&input, "at") {
            Some(at) => render_at(&t, at, u64_arg(&input, "around").unwrap_or(3) as usize),
            None if input.get("calls").and_then(Value::as_bool) == Some(true) => {
                Ok(render_calls(&calls(&t)))
            }
            None => Ok(render_tree(&t)),
        });
        reply(r)
    }
}

pub struct TraceWhy;

#[async_trait]
impl Tool for TraceWhy {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_why",
            "Explain why an event happened: the chain of causes from the message that started it down to the event.",
            json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "session id; your own session when absent"},
                    "seq": {"type": "integer", "description": "sequence number of the event"}
                },
                "required": ["seq"]
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let Some(seq) = u64_arg(&input, "seq") else {
            return ToolResult::err("seq is required: the sequence number of the event to explain");
        };
        let session = str_arg(&input, "session").unwrap_or_else(|| cx.session.clone());
        reply(load(&cx.host.trace_dir(), &session).and_then(|t| Ok(render_why(&why(&t, seq)?))))
    }
}

pub struct TraceStats;

#[async_trait]
impl Tool for TraceStats {
    fn spec(&self) -> ToolSpec {
        spec(
            "trace_stats",
            "Statistics over traces: turns, tool calls, per-tool errors and latency, common call sequences, retries after failures, tokens and prompt cache hit rate, search hit rate.",
            json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "one session; every session when absent"}
                }
            }),
        )
    }

    async fn call(&self, cx: ToolCx, input: Value) -> ToolResult {
        let dir = cx.host.trace_dir();
        reply(stats_for(&dir, str_arg(&input, "session").as_deref()))
    }
}

fn stats_for(dir: &Path, session: Option<&str>) -> anyhow::Result<String> {
    let traces = match session {
        Some(s) => vec![load(dir, s)?],
        None => load_all(dir),
    };
    Ok(render_stats(&stats(&traces)))
}
